//! Single-writer state lock.
//!
//! One Hub identity may own a state directory at a time. The lock is an
//! OS-released exclusive file lock on `<state_dir>/hub.lock`: a second process
//! (or a second [`crate::router::Hub`] in the same process) fails to open, and
//! the kernel releases the lock when the file handle is dropped, including
//! after a crash. No stale lock file needs cleanup.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fs4::{FileExt as Fs4FileExt, TryLockError};

use crate::error::{HubError, HubResult};

/// Holds the exclusive lock for the lifetime of a Hub.
pub struct StateLock {
    file: Mutex<Option<File>>,
    path: PathBuf,
}

impl std::fmt::Debug for StateLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateLock").finish_non_exhaustive()
    }
}

impl StateLock {
    /// Acquire the exclusive lock for `state_dir`, creating the directory when
    /// necessary. A lock already held by another writer yields
    /// [`HubError::StateLocked`].
    pub fn acquire(state_dir: &Path) -> HubResult<Self> {
        std::fs::create_dir_all(state_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        let path = state_dir.join("hub.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        match Fs4FileExt::try_lock(&file) {
            Ok(()) => Ok(Self {
                file: Mutex::new(Some(file)),
                path,
            }),
            Err(TryLockError::WouldBlock) => Err(HubError::StateLocked),
            Err(TryLockError::Error(error)) => Err(HubError::Io(error)),
        }
    }

    /// Path of the lock file. Exposed for diagnostics that must stay path-free:
    /// callers should not print it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Release the lock before the owner is dropped.
    pub fn release(&self) {
        let mut guard = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.take();
    }

    /// True while the lock is held by this value.
    pub fn is_held(&self) -> bool {
        self.file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_writer_is_refused_until_the_first_releases() {
        let dir = tempfile::tempdir().expect("temp dir");
        let first = StateLock::acquire(dir.path()).expect("first lock");
        assert!(first.is_held());
        assert!(matches!(
            StateLock::acquire(dir.path()),
            Err(HubError::StateLocked)
        ));
        first.release();
        assert!(!first.is_held());
        let second = StateLock::acquire(dir.path()).expect("second lock after release");
        assert!(second.is_held());
    }

    #[test]
    fn dropping_the_lock_releases_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        {
            let _first = StateLock::acquire(dir.path()).expect("lock");
        }
        let _second = StateLock::acquire(dir.path()).expect("reacquire after drop");
    }

    #[cfg(unix)]
    #[test]
    fn lock_and_state_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("state");
        let lock = StateLock::acquire(&dir).expect("lock");
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(lock.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn lock_debug_and_path_do_not_expose_state_material() {
        let dir = tempfile::tempdir().expect("temp dir");
        let lock = StateLock::acquire(dir.path()).expect("lock");
        assert!(lock.path().ends_with("hub.lock"));
        assert!(!format!("{lock:?}").contains("hub.lock"));
        assert!(lock.is_held());
    }
}
