//! Local attachment writes, atomic commits, and download-owned cleanup.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::api::{CoreError, CoreResult};

const STAGING_ATTEMPTS: usize = 16;
/// A partial file older than this cannot belong to an active transfer: the
/// Host policy caps one transfer well below this window.
const STAGING_FILE_RETENTION: Duration = Duration::from_secs(48 * 60 * 60);

/// One download-owned staging file. Dropping it removes only its own bytes.
pub(super) struct StagingFile {
    path: PathBuf,
    pub(super) file: Option<std::fs::File>,
}

impl StagingFile {
    pub(super) fn create(directory: &Path) -> CoreResult<Self> {
        sweep_stale_staging_files(directory);
        for _ in 0..STAGING_ATTEMPTS {
            let path = directory.join(format!(
                ".whalerein-download-{}.part",
                crate::util::random_id(16)
            ));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(save_error(&error)),
            }
        }
        Err(CoreError::Internal(
            "attachment staging file could not be created".into(),
        ))
    }

    pub(super) fn write_all(&mut self, bytes: &[u8]) -> CoreResult<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| CoreError::Internal("attachment staging file is closed".into()))?;
        file.write_all(bytes).map_err(|error| save_error(&error))
    }

    pub(super) fn sync_all(&mut self) -> CoreResult<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| CoreError::Internal("attachment staging file is closed".into()))?;
        file.sync_all().map_err(|error| save_error(&error))
    }

    pub(super) fn commit(self, target: &Path, overwrite: bool) -> CoreResult<PathBuf> {
        self.commit_with(target, overwrite, link_file, sync_directory)
    }

    /// Commit with injectable link and directory-sync operations.
    ///
    /// `link` is the no-overwrite primitive. Filesystems such as exFAT and SMB
    /// reject `hard_link`; a failed link therefore falls back to an exclusive
    /// create plus a copy that preserves no-overwrite semantics. `sync`
    /// flushes the parent directory and must not be ignored: a reported
    /// success would otherwise not be durable.
    pub(super) fn commit_with<L, S>(
        mut self,
        target: &Path,
        overwrite: bool,
        link: L,
        sync: S,
    ) -> CoreResult<PathBuf>
    where
        L: FnOnce(&Path, &Path) -> std::io::Result<()>,
        S: FnOnce(&Path) -> CoreResult<()>,
    {
        self.file.take();
        if overwrite {
            replace_file(&self.path, target)?;
        } else {
            match link(&self.path, target) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&self.path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(CoreError::Conflict(
                        "destination already exists; choose another name or replace it".into(),
                    ))
                }
                Err(_) => {
                    // exFAT and SMB do not implement hard links. Copy into a
                    // freshly created target instead of overwriting an existing
                    // file; any partial target is removed on failure.
                    copy_no_overwrite(&self.path, target)?;
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
        sync(target.parent().unwrap_or_else(|| Path::new(".")))?;
        Ok(target.to_path_buf())
    }
}

/// Remove download-owned partial files left behind by a killed process.
fn sweep_stale_staging_files(directory: &Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(".whalerein-download-") || !name.ends_with(".part") {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > STAGING_FILE_RETENTION {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub(super) fn link_file(staging: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::hard_link(staging, target)
}

/// Create `target` exclusively and copy the staging bytes into it. Never
/// replaces an existing final file and removes the partial target on failure.
fn copy_no_overwrite(staging: &Path, target: &Path) -> CoreResult<()> {
    let mut source = std::fs::File::open(staging).map_err(|error| save_error(&error))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut destination = match options.open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(CoreError::Conflict(
                "destination already exists; choose another name or replace it".into(),
            ))
        }
        Err(error) => return Err(save_error(&error)),
    };
    let result = std::io::copy(&mut source, &mut destination).and_then(|_| destination.sync_all());
    if let Err(error) = result {
        drop(destination);
        let _ = std::fs::remove_file(target);
        return Err(save_error(&error));
    }
    Ok(())
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        self.file.take();
        // The staging path is download-owned. After a successful rename it is
        // already gone; after a hard-link commit this removes the extra name.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(not(windows))]
fn replace_file(staging: &Path, target: &Path) -> CoreResult<()> {
    std::fs::rename(staging, target).map_err(|error| save_error(&error))
}

#[cfg(windows)]
fn replace_file(staging: &Path, target: &Path) -> CoreResult<()> {
    if !target.exists() {
        return std::fs::rename(staging, target).map_err(|error| save_error(&error));
    }
    let backup = target.with_file_name(format!(
        ".whalerein-download-{}.replaced",
        crate::util::random_id(16)
    ));
    std::fs::rename(target, &backup).map_err(|error| save_error(&error))?;
    match std::fs::rename(staging, target) {
        Ok(()) => {
            let _ = std::fs::remove_file(&backup);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::rename(&backup, target);
            Err(save_error(&error))
        }
    }
}

fn sync_directory(directory: &Path) -> CoreResult<()> {
    #[cfg(unix)]
    {
        let file = std::fs::File::open(directory).map_err(|error| save_error(&error))?;
        file.sync_all().map_err(|error| save_error(&error))?;
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
    }
    Ok(())
}

/// Map a local save failure to a bounded diagnostic code and a stable error.
/// The operating-system message may contain a path, so it is never exposed.
pub(super) fn save_error(error: &std::io::Error) -> CoreError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => {
            CoreError::Internal("attachment destination is not writable".into())
        }
        std::io::ErrorKind::StorageFull => {
            CoreError::Internal("attachment destination has no free space".into())
        }
        std::io::ErrorKind::AlreadyExists => CoreError::Conflict(
            "destination already exists; choose another name or replace it".into(),
        ),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            CoreError::InvalidInput("attachment destination does not exist".into())
        }
        _ => CoreError::Internal("attachment could not be saved locally".into()),
    }
}

#[cfg(test)]
pub(crate) fn save_error_code(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::StorageFull => "disk_full",
        std::io::ErrorKind::AlreadyExists => "collision",
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => "destination_missing",
        _ => "save_failed",
    }
}

pub(super) fn validate_destination(path: &Path) -> CoreResult<()> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            CoreError::InvalidInput("attachment destination directory does not exist".into())
        } else {
            save_error(&error)
        }
    })?;
    if !metadata.is_dir() {
        return Err(CoreError::InvalidInput(
            "attachment destination must be a directory".into(),
        ));
    }
    Ok(())
}
