use crate::error::{Error, Result};
use crate::filter::LOCK_FILE_NAME;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

/// Exclusive advisory `flock(2)` on `<mirror>/.git-fs-watcher.lock`
/// preventing concurrent watcher instances from writing to the same mirror.
#[derive(Debug)]
pub struct MirrorLock {
    _file: File,
    path: PathBuf,
}

impl MirrorLock {
    pub fn acquire(mirror_root: &Path) -> Result<Self> {
        let path = mirror_root.join(LOCK_FILE_NAME);
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| Error::io(&path, e))?;

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Err(Error::AlreadyRunning(mirror_root.to_path_buf()));
            }
            return Err(Error::io(&path, err));
        }

        let _ = file.set_len(0);
        let _ = writeln!(file, "{}", std::process::id());
        let _ = file.flush();

        Ok(Self { _file: file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Non-blocking check for whether another process currently holds the mirror lock.
    pub fn is_locked(mirror_root: &Path) -> bool {
        let path = mirror_root.join(LOCK_FILE_NAME);
        let Ok(file) = OpenOptions::new().read(true).write(true).open(&path) else {
            return false;
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            false
        } else {
            let err = std::io::Error::last_os_error();
            err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn exclusive_lock_prevents_second_acquire() {
        let tmp = TempDir::new().unwrap();
        let lock1 = MirrorLock::acquire(tmp.path()).unwrap();
        assert!(MirrorLock::is_locked(tmp.path()));

        let err = MirrorLock::acquire(tmp.path()).unwrap_err();
        assert!(matches!(err, Error::AlreadyRunning(_)));

        drop(lock1);
        assert!(!MirrorLock::is_locked(tmp.path()));
        let _lock2 = MirrorLock::acquire(tmp.path()).unwrap();
    }
}
