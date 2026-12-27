//! Keep private child operations bound to one verified directory.
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

fn entry_name(name: &str) -> io::Result<CString> {
    if matches!(name, "" | "." | "..") || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one directory entry",
        ));
    }
    Ok(CString::new(name)?)
}

use crate::anchored_file::{
    ensure_private_directory_fd, is_private_regular_file, open_at, open_state_directory,
    owned_by_current_user, read_at_most, DIRECTORY_FLAGS, PRIVATE_FILE_FLAGS,
};

pub(crate) struct AnchoredDir(File);

impl AnchoredDir {
    pub fn open_readonly(path: &Path) -> io::Result<Option<Self>> {
        match open_state_directory(path) {
            Ok(file) => {
                Self::verify_dir(&file)?;
                Ok(Some(Self(file)))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn open_or_create(path: &Path) -> io::Result<Self> {
        let file = ensure_private_directory_fd(path)?;
        Self::verify_dir(&file)?;
        Ok(Self(file))
    }

    fn verify_dir(file: &File) -> io::Result<()> {
        let meta = file.metadata()?;
        if !meta.is_dir()
            || !owned_by_current_user(&meta)
            || meta.mode() & 0o077 != 0
            || meta.nlink() == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "state directory failed private ownership verification",
            ));
        }
        Ok(())
    }

    pub fn ensure_cache_tag(&self) {
        super::ensure_cache_directory_tag_at(&self.0);
    }

    pub fn list_names(&self) -> io::Result<Vec<String>> {
        // dup(2) shares the directory offset. A new description of the
        // same directory keeps repeated scans independent, even after rename.
        let fd = open_at(&self.0, c".", DIRECTORY_FLAGS, 0)?.into_raw_fd();
        // SAFETY: on success the stream exclusively owns fd. Otherwise
        // fdopendir leaves it open and we close it on the error path.
        let dir_ptr = unsafe { libc::fdopendir(fd) };
        if dir_ptr.is_null() {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        struct DirGuard(*mut libc::DIR);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                unsafe { libc::closedir(self.0) };
            }
        }
        let _guard = DirGuard(dir_ptr);
        let mut names = Vec::new();
        loop {
            // SAFETY: readdir returns null on EOF or error; errno cleared beforehand.
            #[cfg(target_os = "macos")]
            let errno_ptr = unsafe { libc::__error() };
            #[cfg(not(target_os = "macos"))]
            let errno_ptr = unsafe { libc::__errno_location() };
            unsafe { *errno_ptr = 0 };
            let entry = unsafe { libc::readdir(dir_ptr) };
            if entry.is_null() {
                let err_no = unsafe { *errno_ptr };
                if err_no != 0 {
                    return Err(io::Error::from_raw_os_error(err_no));
                }
                break;
            }
            let name_c = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            let bytes = name_c.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if let Ok(name) = std::str::from_utf8(bytes) {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    pub fn stat_nofollow(&self, name: &str) -> io::Result<libc::stat> {
        let cname = entry_name(name)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: self.0 is a valid directory FD and cname is NUL-terminated.
        if unsafe {
            libc::fstatat(
                self.0.as_raw_fd(),
                cname.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(st)
    }

    pub fn open_child_dir_readonly(&self, name: &str) -> io::Result<Option<Self>> {
        let cname = entry_name(name)?;
        match open_at(&self.0, &cname, DIRECTORY_FLAGS, 0) {
            Ok(file) => {
                Self::verify_dir(&file)?;
                Ok(Some(Self(file)))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn open_or_create_child_dir(&self, name: &str) -> io::Result<Self> {
        if let Some(existing) = self.open_child_dir_readonly(name)? {
            return Ok(existing);
        }
        let cname = entry_name(name)?;
        // SAFETY: self.0 owns a valid directory FD and cname is NUL-terminated.
        if unsafe { libc::mkdirat(self.0.as_raw_fd(), cname.as_ptr(), 0o700) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        let file = open_at(&self.0, &cname, DIRECTORY_FLAGS, 0)?;
        Self::verify_dir(&file)?;
        self.0.sync_all()?;
        Ok(Self(file))
    }

    fn open_private_at(
        &self,
        name: &str,
        flags: libc::c_int,
        mode: libc::mode_t,
        optional: bool,
    ) -> io::Result<Option<File>> {
        let cname = entry_name(name)?;
        let file = match open_at(&self.0, &cname, flags | PRIVATE_FILE_FLAGS, mode) {
            Ok(f) => f,
            Err(e) if optional && e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !is_private_regular_file(&file.metadata()?) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing non-private or hard-linked state file {name}"),
            ));
        }
        Ok(Some(file))
    }

    pub fn read_file_optional(&self, name: &str, max_bytes: u64) -> io::Result<Option<Vec<u8>>> {
        let Some(file) = self.open_file_read(name)? else {
            return Ok(None);
        };
        let len = file.metadata()?.len();
        if len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("state file {name} exceeds {max_bytes} B limit"),
            ));
        }
        let bytes = read_at_most(&file, len, max_bytes + 1)?;
        if bytes.len() as u64 > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("state file {name} exceeded {max_bytes} B limit during read"),
            ));
        }
        Ok(Some(bytes))
    }

    pub fn open_file_read(&self, name: &str) -> io::Result<Option<File>> {
        self.open_private_at(name, libc::O_RDONLY, 0, true)
    }

    pub fn open_file_append(&self, name: &str) -> io::Result<File> {
        Ok(self
            .open_private_at(name, libc::O_RDWR | libc::O_CREAT, 0o600, false)?
            .expect("non-optional open returns file"))
    }

    pub fn write_file_atomic(&self, name: &str, bytes: &[u8], sync: bool) -> io::Result<()> {
        entry_name(name)?;
        super::write_anchored_parts_atomic(&self.0, name, &[bytes], sync)
    }

    pub fn unlink(&self, name: &str) -> io::Result<()> {
        let cname = entry_name(name)?;
        // SAFETY: self.0 is a valid directory FD and cname is NUL-terminated.
        if unsafe { libc::unlinkat(self.0.as_raw_fd(), cname.as_ptr(), 0) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
        }
        Ok(())
    }

    pub fn sync(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    pub fn open_lock_file(&self, name: &str) -> io::Result<File> {
        self.open_file_append(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_state::TempStateDir;

    #[test]
    fn repeated_scans_and_replacements_stay_in_the_opened_directory() {
        let state = TempStateDir::new();
        let path = state.join("records");
        let dir = AnchoredDir::open_or_create(&path).unwrap();
        dir.write_file_atomic("alpha", b"first", true).unwrap();
        assert_eq!(dir.list_names().unwrap(), ["alpha"]);
        let moved = state.join("old");
        std::fs::rename(&path, &moved).unwrap();
        let replacement = AnchoredDir::open_or_create(&path).unwrap();
        replacement
            .write_file_atomic("alpha", b"replacement", true)
            .unwrap();
        dir.write_file_atomic("beta", b"next", false).unwrap();
        assert_eq!(dir.list_names().unwrap(), ["alpha", "beta"]);
        dir.unlink("alpha").unwrap();
        assert_eq!(dir.list_names().unwrap(), ["beta"]);
        assert_eq!(std::fs::read(path.join("alpha")).unwrap(), b"replacement");
        assert!(!path.join("beta").exists());
        for invalid in ["", ".", "..", "../alpha", "a/b", "/tmp", "a\0b"] {
            assert!(dir.write_file_atomic(invalid, b"bad", false).is_err());
            assert!(dir.open_file_read(invalid).is_err());
            assert!(dir.unlink(invalid).is_err());
        }
    }
}
