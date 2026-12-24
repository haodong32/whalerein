//! Durable, serialized configuration replacement.
//!
//! Cooperating Core/Host writers serialize through the shared SQLite sidecar
//! `<config>.lock.sqlite`, table `whalerein_config_lock`. SQLite releases the
//! `BEGIN IMMEDIATE` transaction when the process exits, including on crash.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::Connection;

use super::ConfigurationError;

pub(crate) const LOCK_TABLE: &str = "whalerein_config_lock";

/// Temp siblings older than this are crash residue, not an in-flight write.
///
/// Every writer creates its temporary with a random suffix and finishes in
/// milliseconds; an hour is far beyond any live write, so removing an older
/// sibling cannot race another cooperating writer.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

pub(crate) fn lock_path(config: &Path) -> PathBuf {
    let mut path = config.as_os_str().to_os_string();
    path.push(".lock.sqlite");
    PathBuf::from(path)
}

/// Held SQLite write transaction. Dropping it rolls back and lets the OS
/// release the lock even when the caller never commits.
pub(crate) struct ConfigLock {
    connection: Connection,
    finished: bool,
}

impl ConfigLock {
    pub(crate) fn acquire(path: &Path) -> Result<Self, ConfigurationError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| ConfigurationError::Storage)?;
        }
        let connection = Connection::open(path).map_err(|_| ConfigurationError::Storage)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(30))
            .map_err(|_| ConfigurationError::Storage)?;
        connection
            .execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {LOCK_TABLE} (id INTEGER PRIMARY KEY);"
            ))
            .map_err(|_| ConfigurationError::Storage)?;
        connection
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(|_| ConfigurationError::Storage)?;
        Ok(Self {
            connection,
            finished: false,
        })
    }

    pub(crate) fn commit(mut self) {
        let _ = self.connection.execute_batch("COMMIT");
        self.finished = true;
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
    }
}

/// Durable atomic replace: temp in the same directory, fsync file, rename, fsync
/// directory. A failure never removes the previous complete document.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), ConfigurationError> {
    write_with_fault(
        path,
        bytes,
        path.parent().ok_or(ConfigurationError::Storage)?,
    )
}

pub(crate) fn write_with_temporary_parent(
    path: &Path,
    bytes: &[u8],
    temporary_parent: &Path,
) -> Result<(), ConfigurationError> {
    write_with_fault(path, bytes, temporary_parent)
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static FAULT: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn fault_at(point: u8) -> bool {
    FAULT.get() == point
}

fn write_with_fault(
    path: &Path,
    bytes: &[u8],
    temporary_parent: &Path,
) -> Result<(), ConfigurationError> {
    #[cfg(test)]
    if fault_at(1) {
        return Err(ConfigurationError::Storage);
    }
    let parent = path.parent().ok_or(ConfigurationError::Storage)?;
    std::fs::create_dir_all(parent).map_err(|_| ConfigurationError::Storage)?;
    let name = path.file_name().ok_or(ConfigurationError::Storage)?;
    remove_stale_temporaries(parent, name);
    if temporary_parent != parent {
        // The instance manifest stages beside the data directory so its own
        // strict directory scan never sees a temporary entry; that staging
        // directory can hold crash residue too.
        remove_stale_temporaries(temporary_parent, name);
    }
    let temporary = temporary_parent.join(format!(
        ".{}.tmp-{}",
        name.to_string_lossy(),
        crate::util::random_id(16)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|_| ConfigurationError::Storage)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600)).map_err(
            |_| {
                let _ = std::fs::remove_file(&temporary);
                ConfigurationError::Storage
            },
        )?;
    }
    let result = (|| {
        file.write_all(bytes)
            .map_err(|_| ConfigurationError::Storage)?;
        file.sync_all().map_err(|_| ConfigurationError::Storage)?;
        #[cfg(test)]
        if fault_at(2) {
            return Err(ConfigurationError::Storage);
        }
        drop(file);
        std::fs::rename(&temporary, path).map_err(|_| ConfigurationError::Storage)?;
        #[cfg(test)]
        if fault_at(3) {
            return Err(ConfigurationError::Storage);
        }
        #[cfg(unix)]
        {
            let directory = std::fs::File::open(parent).map_err(|_| ConfigurationError::Storage)?;
            directory
                .sync_all()
                .map_err(|_| ConfigurationError::Storage)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Remove crash residue for one target: regular temp siblings that have not
/// been touched for [`STALE_TEMP_AGE`]. In-flight temps are fresh and are left
/// alone, so concurrent cooperating writers cannot be disturbed.
fn remove_stale_temporaries(parent: &Path, name: &std::ffi::OsStr) {
    let prefix = format!(".{}.tmp-", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        if !file_name.starts_with(&prefix) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        // Only regular files: never follow or delete a directory/symlink here.
        if !metadata.is_file() {
            continue;
        }
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_TEMP_AGE);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
