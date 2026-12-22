//! Where this command's stdout goes: shown to the caller, or into a file or another command.
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt};

#[cfg(unix)]
fn stat(fd: BorrowedFd) -> Option<std::fs::Metadata> {
    std::fs::File::from(fd.try_clone_to_owned().ok()?)
        .metadata()
        .ok()
}

/// Whether stdout is a pipe that does not also carry stderr.
#[cfg(unix)]
pub(crate) fn stdout_is_separate_pipe() -> bool {
    let Some(out) = stat(std::io::stdout().as_fd()) else {
        return false;
    };
    let kind = out.file_type();
    (kind.is_fifo() || kind.is_socket())
        && stat(std::io::stderr().as_fd())
            .is_none_or(|err| (err.dev(), err.ino()) != (out.dev(), out.ino()))
}

/// Whether stdout is saved with `>` or read by another command, so nobody sees it as printed.
///
/// Agent harnesses also capture stdout in a pipe or a file. They hold the pipe themselves instead
/// of reading it as standard input, and append to a file that stdout and stderr share. Anything
/// unclear counts as shown.
#[cfg(unix)]
pub(crate) fn stdout_is_saved_or_piped() -> bool {
    let stdout = std::io::stdout();
    let Some(out) = stat(stdout.as_fd()) else {
        return false;
    };
    if out.is_file() {
        use std::os::fd::AsRawFd;
        // SAFETY: F_GETFL only reads the flags of a descriptor this process holds open.
        let flags = unsafe { libc::fcntl(stdout.as_raw_fd(), libc::F_GETFL) };
        return flags != -1 && flags & libc::O_APPEND == 0;
    }
    if !out.file_type().is_fifo() {
        return false;
    }
    // The shell may still be starting the reader.
    (0..3).any(|look| {
        if look > 0 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        a_command_reads_stdout()
    })
}

/// Whether a process of this user has the other end of the stdout pipe as its standard input.
#[cfg(target_os = "macos")]
fn a_command_reads_stdout() -> bool {
    /// `struct pipe_fdinfo` from `<sys/proc_info.h>`, which `libc` does not declare.
    #[repr(C)]
    struct PipeFdInfo {
        file_and_stat: [u64; 20],
        handle: u64,
        peer_handle: u64,
        status: libc::c_int,
        reserved: libc::c_int,
    }
    const PROC_UID_ONLY: u32 = 4;
    const PROC_PIDFDPIPEINFO: libc::c_int = 6;

    let pipe = |pid: libc::pid_t, fd: libc::c_int| {
        let size = std::mem::size_of::<PipeFdInfo>() as libc::c_int;
        // SAFETY: the struct is plain integers and the kernel writes at most `size` bytes to it.
        let (written, info) = unsafe {
            let mut info: PipeFdInfo = std::mem::zeroed();
            let target = (&mut info as *mut PipeFdInfo).cast();
            let written = libc::proc_pidfdinfo(pid, fd, PROC_PIDFDPIPEINFO, target, size);
            (written, info)
        };
        (written == size).then_some(info)
    };
    let Some(reader) = pipe(std::process::id() as libc::pid_t, 1)
        .map(|own| own.peer_handle)
        .filter(|&handle| handle != 0)
    else {
        return false;
    };
    // SAFETY: a null buffer asks for the size. The second call gets the real buffer and its size.
    let pids = unsafe {
        let uid = libc::getuid();
        let bytes = libc::proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0);
        let width = std::mem::size_of::<libc::pid_t>();
        let mut pids = vec![0 as libc::pid_t; usize::try_from(bytes).unwrap_or(0) / width + 64];
        let room = (pids.len() * width) as libc::c_int;
        let bytes = libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), room);
        pids.truncate(usize::try_from(bytes).unwrap_or(0) / width);
        pids
    };
    pids.into_iter()
        .any(|pid| pipe(pid, 0).is_some_and(|input| input.handle == reader))
}

/// Whether a process of this user has the other end of the stdout pipe as its standard input.
#[cfg(target_os = "linux")]
fn a_command_reads_stdout() -> bool {
    let Some(out) = stat(std::io::stdout().as_fd()) else {
        return false;
    };
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|process| {
        process.file_name().as_encoded_bytes()[0].is_ascii_digit()
            && std::fs::metadata(process.path().join("fd/0"))
                .is_ok_and(|input| (input.dev(), input.ino()) == (out.dev(), out.ino()))
    })
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn a_command_reads_stdout() -> bool {
    false
}

#[cfg(not(unix))]
pub(crate) fn stdout_is_separate_pipe() -> bool {
    false
}

#[cfg(not(unix))]
pub(crate) fn stdout_is_saved_or_piped() -> bool {
    false
}
