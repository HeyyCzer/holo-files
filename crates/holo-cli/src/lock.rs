//! The file a running daemon holds, so there is only one per user and others can tell
//! that it runs.

use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

/// Take the lock for the life of the returned handle. Fails if another process has it.
pub fn acquire(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    imp::acquire(path)
}

/// Whether some process holds the lock.
pub fn held(path: &Path) -> bool {
    path.exists() && imp::held(path)
}

fn options() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(false);
    o
}

/// Holding it means having the file open without sharing it.
#[cfg(windows)]
mod imp {
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;

    pub fn acquire(path: &Path) -> io::Result<File> {
        options().share_mode(0).open(path)
    }

    pub fn held(path: &Path) -> bool {
        let mut o = OpenOptions::new();
        o.write(true).share_mode(0).open(path).is_err()
    }
}

#[cfg(unix)]
mod imp {
    use std::{fs::TryLockError, io::Write, time::Duration};

    use super::*;

    pub fn acquire(path: &Path) -> io::Result<File> {
        let mut file = options().open(path)?;
        let mut tries = 0;
        while let Err(e) = file.try_lock() {
            // `held` takes the lock for an instant: don't mistake that for a daemon.
            tries += 1;
            if tries > 5 || matches!(e, TryLockError::Error(_)) {
                return Err(e.into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        Ok(file)
    }

    pub fn held(path: &Path) -> bool {
        File::open(path).is_ok_and(|f| matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)))
    }
}

/// Process id of the daemon holding the lock.
#[cfg(unix)]
pub fn owner(path: &Path) -> Option<i32> {
    let pid = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    held(path).then_some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("daemon.lock");
        assert!(!held(&path));
        let lock = acquire(&path).unwrap();
        assert!(held(&path));
        assert!(acquire(&path).is_err());
        #[cfg(unix)]
        assert_eq!(owner(&path), Some(std::process::id() as i32));
        drop(lock);
        assert!(!held(&path));
        acquire(&path).unwrap();
    }
}
