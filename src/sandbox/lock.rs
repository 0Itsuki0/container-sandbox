//! One operation at a time on a sandbox, across the daemon and the CLI: held around changing its
//! container, network and folders (`run`, `stop`, `rm`, `prune`, `daemon stop`). Per sandbox:
//! operations on different sandboxes don't wait for each other.

use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use anyhow::Result;

use crate::file_lock::lock_file;
use crate::paths;

/// Released when dropped.
pub(super) struct SandboxLock {
    _file: File,
    path: PathBuf,
}

/// Wait for, then take, sandbox `name`'s lock.
pub(super) fn acquire(name: &str) -> Result<SandboxLock> {
    super::ensure_valid_name(name)?;
    lock_at(paths::sandbox_lock_file(name)?)
}

fn lock_at(path: PathBuf) -> Result<SandboxLock> {
    loop {
        let file = lock_file(&path)?;
        // A lock is on the file, not its path: if `delete_file` removed it while this waited,
        // the lock is on a nameless file, and another process may lock a new one at the path.
        // Only a lock on the file still at the path counts.
        let locked = file.metadata()?.ino();
        if std::fs::metadata(&path).is_ok_and(|current| current.ino() == locked) {
            return Ok(SandboxLock { _file: file, path });
        }
    }
}

impl SandboxLock {
    /// Delete the lock file, still holding it: the sandbox is gone. Anyone waiting on it finds
    /// it gone once this lock is released, and locks a new one (`lock`).
    pub(super) fn delete_file(&self) -> Result<()> {
        std::fs::remove_file(&self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_waiter_relocks_the_new_file_after_the_holder_deletes_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("api.lock");
        let first = lock_at(path.clone())?;

        // Waits on the file `first` holds.
        let (locked, waiter_locked) = mpsc::channel();
        let waiter_path = path.clone();
        let waiter = thread::spawn(move || {
            let lock = lock_at(waiter_path).unwrap();
            locked.send(()).unwrap();
            thread::sleep(Duration::from_millis(300));
            drop(lock);
        });
        thread::sleep(Duration::from_millis(100));
        first.delete_file()?;
        drop(first);
        waiter_locked.recv_timeout(Duration::from_secs(5))?;

        // The waiter holds the file now at the path, so a third locker must wait for it.
        let start = std::time::Instant::now();
        let third = lock_at(path.clone())?;
        assert!(start.elapsed() >= Duration::from_millis(150), "the third lock didn't wait");
        drop(third);
        waiter.join().unwrap();
        Ok(())
    }
}
