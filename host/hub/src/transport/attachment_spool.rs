//! Stream an attachment into an encrypted temporary object file.
//!
//! The caller feeds native chunks as they arrive; only one plaintext frame and
//! one ciphertext frame are held in memory at a time.
//!
//! Both the spooler and the finished spool own their temporary file: dropping
//! either removes it, so a failed create, push, finish or upload never leaves a
//! `whalerein-attachment-*` file behind. Removal is best effort and idempotent,
//! and `finish` hands the path to `SpooledAttachment` before the spooler drops
//! so a file still in use is never deleted.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use whalerein_crypto::attachment_stream::{FrameEncryptor, FRAME_BYTES};

fn remove_spool_file(path: &Path) -> Option<()> {
    // A successful upload may have removed the file already; a retry after an
    // error may find it gone too. Only a real removal failure is ignored here,
    // because Drop cannot report it or retry safely.
    std::fs::remove_file(path).ok()
}

pub struct SpooledAttachment {
    /// The exact file handle the spool wrote. Uploads reuse it instead of
    /// reopening the path, which removes the symlink/rename TOCTOU window.
    file: Option<File>,
    pub path: PathBuf,
    pub ciphertext_bytes: u64,
    pub ciphertext_sha256: [u8; 32],
    pub plaintext_bytes: u64,
    pub plaintext_sha256: [u8; 32],
}

impl SpooledAttachment {
    /// The already-open spool file for an upload.
    pub fn file(&self) -> &File {
        self.file.as_ref().expect("spool file")
    }
}

impl Drop for SpooledAttachment {
    fn drop(&mut self) {
        // Close before unlinking; Windows refuses to remove an open file.
        self.file.take();
        remove_spool_file(&self.path);
    }
}

pub struct Spooler {
    /// `None` only after `Drop` closed the handle, before removing the file.
    file: Option<File>,
    /// `None` once `finish` handed the path to `SpooledAttachment`.
    path: Option<PathBuf>,
    encryptor: Option<FrameEncryptor>,
    plaintext: Sha256,
    plaintext_bytes: u64,
    ciphertext: Sha256,
    ciphertext_bytes: u64,
}

impl Spooler {
    pub fn create(key: &[u8; 32], nonce: &[u8; 7], aad: &[u8]) -> std::io::Result<Self> {
        Self::create_in(&std::env::temp_dir(), key, nonce, aad)
    }

    /// Create one spool in an explicit directory owned by this Host.
    ///
    /// A per-Host directory (under the state directory) makes crash recovery
    /// deterministic: startup can remove every leftover because the state lock
    /// proves no other live writer uses it. A shared `/tmp` cannot make that
    /// guarantee.
    pub fn create_in(
        directory: &std::path::Path,
        key: &[u8; 32],
        nonce: &[u8; 7],
        aad: &[u8],
    ) -> std::io::Result<Self> {
        let path = directory.join(format!(
            "whalerein-attachment-{}",
            hex::encode(crate::util::random_bytes(16))
        ));
        let mut options = File::options();
        options.create_new(true).write(true).read(true);
        // SEC-8: a spool holds encrypted plaintext-derived frames, so it must
        // not be world-readable even with a permissive umask.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        Ok(Self {
            file: Some(file),
            path: Some(path),
            encryptor: Some(FrameEncryptor::new(key, nonce, aad)),
            plaintext: Sha256::new(),
            plaintext_bytes: 0,
            ciphertext: Sha256::new(),
            ciphertext_bytes: 0,
        })
    }

    pub fn push(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.plaintext.update(data);
        self.plaintext_bytes += data.len() as u64;
        let frames = self
            .encryptor
            .as_mut()
            .expect("spool encryptor")
            .push(data)
            .map_err(std::io::Error::other)?;
        self.write_frames(&frames)
    }

    fn write_frames(&mut self, frames: &[u8]) -> std::io::Result<()> {
        if frames.is_empty() {
            return Ok(());
        }
        self.ciphertext.update(frames);
        self.ciphertext_bytes += frames.len() as u64;
        self.file.as_mut().expect("spool file").write_all(frames)
    }

    pub fn finish(mut self) -> std::io::Result<SpooledAttachment> {
        let final_frame = self
            .encryptor
            .take()
            .expect("spool encryptor")
            .finish()
            .map_err(std::io::Error::other)?;
        self.write_frames(&final_frame)?;
        self.file.as_mut().expect("spool file").sync_all()?;
        let ciphertext_sha256 = self.ciphertext.finalize_reset().into();
        let plaintext_sha256 = self.plaintext.finalize_reset().into();
        // Take the path only after every fallible step succeeded. Until then a
        // Drop removes the partial file.
        let path = self.path.take().expect("spool path");
        let file = self.file.take().expect("spool file");
        Ok(SpooledAttachment {
            file: Some(file),
            path,
            ciphertext_bytes: self.ciphertext_bytes,
            ciphertext_sha256,
            plaintext_bytes: self.plaintext_bytes,
            plaintext_sha256,
        })
    }

    #[cfg(test)]
    fn path(&self) -> &Path {
        self.path.as_deref().expect("spool path")
    }

    /// Replace the writable handle with a read-only one so `push` fails exactly
    /// like a full or unwritable disk would.
    #[cfg(test)]
    pub(crate) fn fail_writes(&mut self) -> std::io::Result<()> {
        self.file = Some(File::open(self.path())?);
        Ok(())
    }
}

impl Drop for Spooler {
    fn drop(&mut self) {
        // Close the handle before unlinking: Windows refuses to remove an open
        // file, and every platform benefits from releasing the descriptor first.
        self.file.take();
        if let Some(path) = self.path.take() {
            remove_spool_file(&path);
        }
    }
}

/// Read one uploaded part from a spooled attachment.
///
/// The clone shares the file offset with `file`, so callers must serialize
/// their reads (or seek before each read); the multipart upload loop reads
/// parts sequentially from one writer handle.
pub fn read_part(file: &File, offset: u64, length: usize) -> std::io::Result<Vec<u8>> {
    let mut file = file.try_clone()?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; length];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

/// Remove every spool file in the Host-owned spool directory.
///
/// Only the Host that holds the state lock uses this directory, so at startup
/// every matching file is a crash leftover. Deleting all of them avoids keeping
/// plaintext-derived ciphertext for the full attachment TTL after a crash.
pub fn cleanup_spool_directory(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("whalerein-attachment-") {
            continue;
        }
        if std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Remove spool files left behind by a previous crash.
///
/// Only this Host's `whalerein-attachment-*` prefix is touched, and only files
/// older than the cutoff. A live spool is always younger than the attachment
/// object TTL, so the reaper can never delete an in-progress upload.
pub fn cleanup_stale_spool_files(dir: &Path, older_than_unix_ms: i64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("whalerein-attachment-") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let modified_ms = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(i64::MAX);
        if modified_ms <= older_than_unix_ms && remove_spool_file(&entry.path()).is_some() {
            removed += 1;
        }
    }
    removed
}

pub const SPOOL_FRAME_BYTES: usize = FRAME_BYTES;

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_crypto::attachment_stream::decrypt_frames;

    #[test]
    fn spools_incrementally_and_removes_the_file_on_drop() {
        let key = [1u8; 32];
        let nonce = [2u8; 7];
        let mut spooler = Spooler::create(&key, &nonce, b"aad").unwrap();
        let plaintext = vec![5u8; FRAME_BYTES * 2 + 3];
        for chunk in plaintext.chunks(7777) {
            spooler.push(chunk).unwrap();
        }
        let spooled = spooler.finish().unwrap();
        assert_eq!(spooled.plaintext_bytes, plaintext.len() as u64);
        assert_eq!(
            spooled.ciphertext_bytes,
            std::fs::metadata(&spooled.path).unwrap().len()
        );
        let frames = std::fs::read(&spooled.path).unwrap();
        assert_eq!(
            decrypt_frames(&key, &nonce, b"aad", &frames).unwrap(),
            plaintext
        );
        let path = spooled.path.clone();
        assert!(path.exists());
        drop(spooled);
        assert!(!path.exists(), "SpooledAttachment owns the temp file");
    }

    #[test]
    fn an_aborted_spool_removes_its_file_without_finishing() {
        let spooler = Spooler::create(&[1u8; 32], &[2u8; 7], b"aad").unwrap();
        let path = spooler.path().to_path_buf();
        assert!(path.exists());
        drop(spooler);
        assert!(!path.exists(), "Spooler Drop removes an unfinished spool");
    }

    #[test]
    fn a_spool_write_failure_removes_its_file() {
        let mut spooler = Spooler::create(&[1u8; 32], &[2u8; 7], b"aad").unwrap();
        let path = spooler.path().to_path_buf();
        spooler.fail_writes().unwrap();
        // A short write only buffers, so push a full frame to reach the file.
        assert!(spooler.push(&vec![5u8; FRAME_BYTES + 1]).is_err());
        drop(spooler);
        assert!(!path.exists(), "a failed push must not leak the temp file");
    }

    #[cfg(unix)]
    #[test]
    fn spool_files_are_created_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let spooler = Spooler::create(&[1u8; 32], &[2u8; 7], b"aad").unwrap();
        let mode = std::fs::metadata(spooler.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "spool files must not be group/world readable");
    }

    #[test]
    fn stale_spool_cleanup_removes_only_old_host_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("whalerein-attachment-old");
        let fresh = dir.path().join("whalerein-attachment-fresh");
        let other = dir.path().join("unrelated.tmp");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&fresh, b"fresh").unwrap();
        std::fs::write(&other, b"other").unwrap();
        let now = crate::util::now_unix_ms();
        // A cutoff in the future removes every prefixed file; the unrelated
        // file and a fresh file past the cutoff survive.
        assert_eq!(cleanup_stale_spool_files(dir.path(), now + 60_000), 2);
        assert!(!old.exists());
        assert!(!fresh.exists());
        assert!(other.exists(), "only this Host's spool prefix is touched");

        std::fs::write(&fresh, b"fresh").unwrap();
        assert_eq!(cleanup_stale_spool_files(dir.path(), now - 60_000), 0);
        assert!(fresh.exists(), "a live spool is never reaped");
    }

    #[test]
    fn removing_a_spooled_file_twice_is_idempotent() {
        let spooler = Spooler::create(&[1u8; 32], &[2u8; 7], b"aad").unwrap();
        let spooled = spooler.finish().unwrap();
        let path = spooled.path.clone();
        std::fs::remove_file(&path).unwrap();
        drop(spooled);
        assert!(!path.exists());
        // A second explicit removal behaves like Drop's best-effort retry.
        remove_spool_file(&path);
        assert!(!path.exists());
    }
}
