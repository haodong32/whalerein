//! STREAM AEAD framing for attachment relay objects.

use chacha20poly1305::aead::generic_array::GenericArray;
use chacha20poly1305::aead::stream::{DecryptorBE32, EncryptorBE32};
use chacha20poly1305::aead::Payload;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::CryptoError;

pub const FRAME_BYTES: usize = 1024 * 1024;
/// Four bytes of length prefix plus the 16-byte AEAD tag.
pub const FRAME_OVERHEAD_BYTES: usize = 4 + 16;

pub fn encrypt_frames(
    key: &[u8; 32],
    nonce: &[u8; 7],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut encryptor = EncryptorBE32::<chacha20poly1305::ChaCha20Poly1305>::new(
        GenericArray::from_slice(key),
        GenericArray::from_slice(nonce),
    );
    let mut output = Vec::new();
    let mut rest = plaintext;
    while rest.len() > FRAME_BYTES {
        let (frame, tail) = rest.split_at(FRAME_BYTES);
        let sealed = encryptor
            .encrypt_next(Payload { msg: frame, aad })
            .map_err(|_| CryptoError::NonceExhausted)?;
        output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        output.extend_from_slice(&sealed);
        rest = tail;
    }
    let sealed = encryptor
        .encrypt_last(Payload { msg: rest, aad })
        .map_err(|_| CryptoError::NonceExhausted)?;
    output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
    output.extend_from_slice(&sealed);
    Ok(output)
}

/// Streaming decoder for one complete sequence of attachment records.
pub struct FrameDecryptor {
    inner: Option<DecryptorBE32<chacha20poly1305::ChaCha20Poly1305>>,
}

impl ZeroizeOnDrop for FrameDecryptor {}

impl FrameDecryptor {
    pub fn new(key: &[u8; 32], nonce: &[u8; 7]) -> Self {
        Self {
            inner: Some(DecryptorBE32::new(
                GenericArray::from_slice(key),
                GenericArray::from_slice(nonce),
            )),
        }
    }

    pub fn open_frame(
        &mut self,
        ciphertext: &[u8],
        aad: &[u8],
        last: bool,
    ) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        let payload = Payload {
            msg: ciphertext,
            aad,
        };
        let plaintext = if last {
            self.inner
                .take()
                .ok_or(CryptoError::InvalidAttachmentFrame)?
                .decrypt_last(payload)
        } else {
            self.inner
                .as_mut()
                .ok_or(CryptoError::InvalidAttachmentFrame)?
                .decrypt_next(payload)
        };
        plaintext
            .map(Zeroizing::new)
            .map_err(|_| CryptoError::Authentication)
    }
}

pub fn decrypt_frames(
    key: &[u8; 32],
    nonce: &[u8; 7],
    aad: &[u8],
    frames: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut decryptor = FrameDecryptor::new(key, nonce);
    let mut output = Vec::new();
    let mut rest = frames;
    loop {
        let (length, body) = rest
            .split_first_chunk::<4>()
            .ok_or(CryptoError::InvalidAttachmentFrame)?;
        let len = u32::from_be_bytes(*length) as usize;
        let (frame, tail) = body
            .split_at_checked(len)
            .filter(|(frame, _)| !frame.is_empty())
            .ok_or(CryptoError::InvalidAttachmentFrame)?;
        let plain = decryptor.open_frame(frame, aad, tail.is_empty())?;
        output.extend_from_slice(&plain);
        if tail.is_empty() {
            return Ok(output);
        }
        rest = tail;
    }
}

/// Incremental STREAM encryptor. Full frames are emitted as soon as the
/// 1 MiB plaintext buffer fills; the caller can write each returned chunk to a
/// spool file without ever holding the whole plaintext.
pub struct FrameEncryptor {
    inner: Option<EncryptorBE32<chacha20poly1305::ChaCha20Poly1305>>,
    aad: Vec<u8>,
    buffer: Zeroizing<Vec<u8>>,
}

impl ZeroizeOnDrop for FrameEncryptor {}

impl FrameEncryptor {
    pub fn new(key: &[u8; 32], nonce: &[u8; 7], aad: &[u8]) -> Self {
        Self {
            inner: Some(EncryptorBE32::new(
                GenericArray::from_slice(key),
                GenericArray::from_slice(nonce),
            )),
            aad: aad.to_vec(),
            buffer: Zeroizing::new(Vec::with_capacity(FRAME_BYTES)),
        }
    }

    /// Append plaintext and return any complete encrypted frames.
    ///
    /// A full 1 MiB buffer is flushed with `encrypt_next` only when more
    /// plaintext follows, so an input whose total length is an exact positive
    /// multiple of `FRAME_BYTES` seals its final frame with `encrypt_last` and
    /// stays byte-identical to [`encrypt_frames`].
    pub fn push(&mut self, mut data: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut output = Vec::new();
        while !data.is_empty() {
            if self.buffer.len() == FRAME_BYTES {
                self.flush_next(&mut output)?;
            }
            let take = (FRAME_BYTES - self.buffer.len()).min(data.len());
            self.buffer.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        Ok(output)
    }

    fn flush_next(&mut self, output: &mut Vec<u8>) -> Result<(), CryptoError> {
        let encryptor = self.inner.as_mut().ok_or(CryptoError::NonceExhausted)?;
        let result = encryptor.encrypt_next(Payload {
            msg: &self.buffer,
            aad: &self.aad,
        });
        self.buffer.zeroize();
        let sealed = match result {
            Ok(sealed) => sealed,
            Err(_) => {
                self.inner = None;
                return Err(CryptoError::NonceExhausted);
            }
        };
        output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        output.extend_from_slice(&sealed);
        Ok(())
    }

    /// Seal the final (possibly empty) frame.
    pub fn finish(mut self) -> Result<Vec<u8>, CryptoError> {
        let encryptor = self.inner.take().ok_or(CryptoError::NonceExhausted)?;
        let sealed = encryptor
            .encrypt_last(Payload {
                msg: &self.buffer,
                aad: &self.aad,
            })
            .map_err(|_| CryptoError::NonceExhausted)?;
        let mut frame = Vec::with_capacity(4 + sealed.len());
        frame.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        frame.extend_from_slice(&sealed);
        Ok(frame)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_roundtrips() {
        let key = [3u8; 32];
        let nonce = [4u8; 7];
        for len in [0usize, 1, FRAME_BYTES, FRAME_BYTES + 1, FRAME_BYTES * 2] {
            let plaintext = vec![7u8; len];
            let frames = encrypt_frames(&key, &nonce, b"aad", &plaintext).unwrap();
            assert_eq!(
                decrypt_frames(&key, &nonce, b"aad", &frames).unwrap(),
                plaintext
            );
        }
    }

    #[test]
    fn incremental_encryptor_matches_one_shot() {
        let key = [3u8; 32];
        let nonce = [4u8; 7];
        for len in [
            0usize,
            1,
            FRAME_BYTES,
            FRAME_BYTES + 1,
            FRAME_BYTES * 2,
            FRAME_BYTES * 2 + 17,
        ] {
            let plaintext = vec![9u8; len];
            let expected = encrypt_frames(&key, &nonce, b"aad", &plaintext).unwrap();
            let mut encryptor = FrameEncryptor::new(&key, &nonce, b"aad");
            let mut frames = Vec::new();
            for part in plaintext.chunks(12345) {
                frames.extend_from_slice(&encryptor.push(part).unwrap());
            }
            frames.extend_from_slice(&encryptor.finish().unwrap());
            assert_eq!(
                frames.len(),
                expected.len(),
                "frame length mismatch for len={len}"
            );
            assert_eq!(frames, expected, "mismatch for len={len}");
            assert_eq!(
                decrypt_frames(&key, &nonce, b"aad", &frames).unwrap(),
                plaintext
            );
        }

        // Verify chunk-size invariance across 0-byte, 1-byte, half-frame, and
        // exact FRAME_BYTES pushes at exact frame boundaries.
        for len in [
            0usize,
            1,
            FRAME_BYTES - 1,
            FRAME_BYTES,
            FRAME_BYTES + 1,
            FRAME_BYTES * 2,
        ] {
            let plaintext = vec![5u8; len];
            let expected = encrypt_frames(&key, &nonce, b"aad", &plaintext).unwrap();
            for chunk_size in [FRAME_BYTES / 2, FRAME_BYTES] {
                let mut encryptor = FrameEncryptor::new(&key, &nonce, b"aad");
                let mut frames = Vec::new();
                frames.extend_from_slice(&encryptor.push(&[]).unwrap());
                for part in plaintext.chunks(chunk_size) {
                    frames.extend_from_slice(&encryptor.push(part).unwrap());
                    frames.extend_from_slice(&encryptor.push(&[]).unwrap());
                }
                frames.extend_from_slice(&encryptor.finish().unwrap());
                assert_eq!(
                    frames.len(),
                    expected.len(),
                    "frame length mismatch for len={len} chunk_size={chunk_size}"
                );
                assert_eq!(frames, expected);
            }
        }

        // 1-byte push across the exact FRAME_BYTES boundary: push FRAME_BYTES-1
        // bytes, then 1 byte (reaches FRAME_BYTES without flushing), then 0 bytes,
        // then 1 more byte (flushes the full first frame), then finish.
        let boundary = vec![11u8; FRAME_BYTES + 1];
        let expected_boundary = encrypt_frames(&key, &nonce, b"aad", &boundary).unwrap();
        let mut encryptor = FrameEncryptor::new(&key, &nonce, b"aad");
        let mut frames = Vec::new();
        frames.extend_from_slice(&encryptor.push(&boundary[..FRAME_BYTES - 1]).unwrap());
        assert!(frames.is_empty());
        frames.extend_from_slice(
            &encryptor
                .push(&boundary[FRAME_BYTES - 1..FRAME_BYTES])
                .unwrap(),
        );
        assert!(
            frames.is_empty(),
            "must not flush exact FRAME_BYTES until more data arrives"
        );
        frames.extend_from_slice(&encryptor.push(&[]).unwrap());
        assert!(frames.is_empty());
        frames.extend_from_slice(&encryptor.push(&boundary[FRAME_BYTES..]).unwrap());
        assert!(
            !frames.is_empty(),
            "subsequent byte must flush the buffered full frame"
        );
        frames.extend_from_slice(&encryptor.finish().unwrap());
        assert_eq!(frames, expected_boundary);
    }

    #[test]
    fn stream_rejects_truncated_and_zero_frames() {
        let key = [3u8; 32];
        let nonce = [4u8; 7];
        assert_eq!(
            decrypt_frames(&key, &nonce, b"aad", b""),
            Err(CryptoError::InvalidAttachmentFrame)
        );
        assert!(decrypt_frames(&key, &nonce, b"aad", b"\x00\x00").is_err());
        assert!(decrypt_frames(&key, &nonce, b"aad", b"\x00\x00\x00\x00").is_err());
        let mut frames = encrypt_frames(&key, &nonce, b"aad", b"hello").unwrap();
        frames.truncate(frames.len() - 1);
        assert!(decrypt_frames(&key, &nonce, b"aad", &frames).is_err());
    }

    #[test]
    fn stream_rejects_tampering() {
        let key = [3u8; 32];
        let nonce = [4u8; 7];
        let mut frames = encrypt_frames(&key, &nonce, b"aad", b"hello").unwrap();
        let last = frames.len() - 1;
        frames[last] ^= 1;
        assert_eq!(
            decrypt_frames(&key, &nonce, b"aad", &frames),
            Err(CryptoError::Authentication)
        );
    }
}
