//! Stream an attachment into an encrypted temporary object file.
//!
//! The caller feeds native chunks as they arrive; only one plaintext frame and
//! one ciphertext frame are held in memory at a time.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

use super::attachment_stream::{FrameEncryptor, FRAME_BYTES};

pub struct SpooledAttachment {
    pub path: PathBuf,
    pub ciphertext_bytes: u64,
    pub ciphertext_sha256: [u8; 32],
    pub plaintext_bytes: u64,
    pub plaintext_sha256: [u8; 32],
}

pub struct Spooler {
    file: File,
    path: PathBuf,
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
            file,
            path,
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
        self.file.write_all(frames)
    }

    pub fn finish(mut self) -> std::io::Result<SpooledAttachment> {
        let final_frame = self.encryptor.take().expect("spool encryptor").finish();
        self.write_frames(&final_frame)?;
        self.file.sync_all()?;
        Ok(SpooledAttachment {
            path: self.path,
            ciphertext_bytes: self.ciphertext_bytes,
            ciphertext_sha256: self.ciphertext.finalize().into(),
            plaintext_bytes: self.plaintext_bytes,
            plaintext_sha256: self.plaintext.finalize().into(),
        })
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
    fn spools_incrementally_and_removes_the_file() {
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
        drop(spooled);
        // SpooledAttachment intentionally owns the path; caller removes it.
        let _ = std::fs::remove_file(path);
    }
}
