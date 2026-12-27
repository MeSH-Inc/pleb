//! Finds running `pleb` processes whose binary has since been replaced on disk.

use std::path::{Path, PathBuf};

use super::client::{stat_identity, FileIdentity};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutdatedProcess {
    pub pid: u32,
    /// Name of the parent process, usually the agent harness that started the server.
    pub parent: Option<String>,
}

#[derive(Debug, Default)]
pub struct PlebProcesses {
    pub running: usize,
    pub outdated: Vec<OutdatedProcess>,
}

/// Lists this user's other `pleb` processes. `exclude` holds PIDs reported elsewhere, such as
/// the shared daemon.
pub fn running_pleb_processes(exclude: &[u32]) -> PlebProcesses {
    let mut found = PlebProcesses::default();
    for pid in platform::pids() {
        if pid == std::process::id()
            || exclude.contains(&pid)
            || platform::name(pid).as_deref() != Some("pleb")
        {
            continue;
        }
        let Some((path, identity)) = platform::executable(pid) else {
            continue;
        };
        found.running += 1;
        if is_outdated(&path, &identity) {
            found.outdated.push(OutdatedProcess {
                pid,
                parent: platform::parent(pid).and_then(platform::name),
            });
        }
    }
    found.outdated.sort_by_key(|process| process.pid);
    found
}

fn is_outdated(path: &Path, running: &FileIdentity) -> bool {
    stat_identity(path).as_ref() != Some(running)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::{c_int, c_void, OsStr};
    use std::os::unix::ffi::OsStrExt;

    const PROC_PIDREGIONPATHINFO: c_int = 8;
    /// The main executable is among the first mappings.
    const MAX_REGIONS: usize = 64;

    /// `struct proc_regioninfo` from `<sys/proc_info.h>`, which `libc` does not define.
    #[repr(C)]
    struct RegionInfo {
        _protection: [u32; 4],
        _offset: u64,
        _counters: [u32; 14],
        address: u64,
        size: u64,
    }

    #[repr(C)]
    struct RegionWithPath {
        region: RegionInfo,
        vnode: libc::vnode_info_path,
    }

    /// Reads one fixed-size `proc_pidinfo` record.
    fn pidinfo<T>(pid: u32, flavor: c_int, arg: u64) -> Option<T> {
        let size = std::mem::size_of::<T>() as c_int;
        let mut record = std::mem::MaybeUninit::<T>::zeroed();
        // SAFETY: the kernel writes at most `size` bytes into `record`. Both record types used
        // here are plain C structs that are valid for every bit pattern.
        unsafe {
            let written = libc::proc_pidinfo(
                pid as c_int,
                flavor,
                arg,
                record.as_mut_ptr().cast::<c_void>(),
                size,
            );
            (written == size).then(|| record.assume_init())
        }
    }

    pub(super) fn pids() -> Vec<u32> {
        // SAFETY: a null buffer asks for the process count.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        let mut pids = vec![0 as libc::pid_t; count.max(0) as usize + 64];
        let bytes = std::mem::size_of_val(pids.as_slice()) as c_int;
        // SAFETY: `pids` provides exactly `bytes` writable bytes.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
        pids.truncate(count.max(0) as usize);
        pids.into_iter()
            .filter(|pid| *pid > 0)
            .map(|pid| pid as u32)
            .collect()
    }

    pub(super) fn name(pid: u32) -> Option<String> {
        let mut buffer = [0u8; 256];
        // SAFETY: `buffer` provides its full length as writable bytes.
        let len = unsafe {
            libc::proc_name(
                pid as c_int,
                buffer.as_mut_ptr().cast::<c_void>(),
                buffer.len() as u32,
            )
        };
        (len > 0).then(|| String::from_utf8_lossy(&buffer[..len as usize]).into_owned())
    }

    pub(super) fn parent(pid: u32) -> Option<u32> {
        pidinfo::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO, 0).map(|info| info.pbi_ppid)
    }

    pub(super) fn executable(pid: u32) -> Option<(PathBuf, FileIdentity)> {
        let mut address = 0;
        for _ in 0..MAX_REGIONS {
            let info = pidinfo::<RegionWithPath>(pid, PROC_PIDREGIONPATHINFO, address)?;
            let raw: Vec<u8> = info
                .vnode
                .vip_path
                .iter()
                .flatten()
                .map(|byte| *byte as u8)
                .take_while(|byte| *byte != 0)
                .collect();
            let path = Path::new(OsStr::from_bytes(&raw));
            if path.file_name() == Some(OsStr::new("pleb")) {
                let stat = &info.vnode.vip_vi.vi_stat;
                // `st_dev` is a signed `dev_t`, which `MetadataExt::dev` sign-extends.
                let identity = FileIdentity::new(stat.vst_dev as i32 as u64, stat.vst_ino);
                return Some((path.to_path_buf(), identity));
            }
            address = info.region.address.checked_add(info.region.size.max(1))?;
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn region_record_matches_the_kernel_layout() {
            assert_eq!(std::mem::size_of::<RegionInfo>(), 96);
            assert_eq!(std::mem::offset_of!(RegionInfo, address), 80);
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    pub(super) fn pids() -> Vec<u32> {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect()
    }

    pub(super) fn name(pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|name| name.trim_end().to_owned())
    }

    pub(super) fn parent(pid: u32) -> Option<u32> {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("PPid:")?.trim().parse().ok())
    }

    pub(super) fn executable(pid: u32) -> Option<(PathBuf, FileIdentity)> {
        // The link target of a replaced file ends in " (deleted)"; following it still works.
        let link = format!("/proc/{pid}/exe");
        let target = std::fs::read_link(&link).ok()?;
        let path = match target.to_str().and_then(|t| t.strip_suffix(" (deleted)")) {
            Some(original) => PathBuf::from(original),
            None => target,
        };
        // Under emulation the link names the emulator, which says nothing about pleb's binary.
        if !path.file_name()?.to_str()?.starts_with("pleb") {
            return None;
        }
        Some((path, stat_identity(Path::new(&link))?))
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod platform {
    use super::*;

    pub(super) fn pids() -> Vec<u32> {
        Vec::new()
    }

    pub(super) fn name(_pid: u32) -> Option<String> {
        None
    }

    pub(super) fn parent(_pid: u32) -> Option<u32> {
        None
    }

    pub(super) fn executable(_pid: u32) -> Option<(PathBuf, FileIdentity)> {
        None
    }
}
