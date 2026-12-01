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

use super::attachment_stream::{FrameEncryptor, FRAME_BYTES};

fn remove_spool_file(path: &Path) {
    // A successful upload may have removed the file already; a retry after an
    // error may find it gone too. Only a real removal failure is ignored here,
    // because Drop cannot report it or retry safely.
    let _ = std::fs::remove_file(path);
}

pub struct SpooledAttachment {
    pub path: PathBuf,
    pub ciphertext_bytes: u64,
    pub ciphertext_sha256: [u8; 32],
    pub plaintext_bytes: u64,
    pub plaintext_sha256: [u8; 32],
}

impl Drop for SpooledAttachment {
    fn drop(&mut self) {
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
        let path = std::env::temp_dir().join(format!(
            "whalerein-attachment-{}",
            hex::encode(crate::util::random_bytes(16))
        ));
        let file = File::options()
            .create_new(true)
            .write(true)
            .read(true)
            .open(&path)?;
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
        let frames = self.encryptor.as_mut().expect("spool encryptor").push(data);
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
        let final_frame = self.encryptor.take().expect("spool encryptor").finish();
        self.write_frames(&final_frame)?;
        self.file.as_mut().expect("spool file").sync_all()?;
        let ciphertext_sha256 = self.ciphertext.finalize_reset().into();
        let plaintext_sha256 = self.plaintext.finalize_reset().into();
        // Take the path only after every fallible step succeeded. Until then a
        // Drop removes the partial file.
        let path = self.path.take().expect("spool path");
        Ok(SpooledAttachment {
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

pub fn read_part(path: &Path, offset: u64, length: usize) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buffer = vec![0u8; length];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

pub const SPOOL_FRAME_BYTES: usize = FRAME_BYTES;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::attachment_stream::decrypt_frames;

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
