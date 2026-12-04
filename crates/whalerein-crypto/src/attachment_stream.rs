//! STREAM AEAD framing for attachment relay objects.

use chacha20poly1305::aead::generic_array::GenericArray;
use chacha20poly1305::aead::stream::{DecryptorBE32, EncryptorBE32};
use chacha20poly1305::aead::Payload;
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub const FRAME_BYTES: usize = 1024 * 1024;

pub fn encrypt_frames(key: &[u8; 32], nonce: &[u8; 7], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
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
            .expect("frame");
        output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        output.extend_from_slice(&sealed);
        rest = tail;
    }
    let sealed = encryptor
        .encrypt_last(Payload { msg: rest, aad })
        .expect("final");
    output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
    output.extend_from_slice(&sealed);
    output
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
    ) -> Result<Zeroizing<Vec<u8>>, crate::CryptoError> {
        let payload = Payload {
            msg: ciphertext,
            aad,
        };
        let plaintext = if last {
            self.inner
                .take()
                .ok_or(crate::CryptoError::InvalidHandshake)?
                .decrypt_last(payload)
        } else {
            self.inner
                .as_mut()
                .ok_or(crate::CryptoError::InvalidHandshake)?
                .decrypt_next(payload)
        };
        plaintext
            .map(Zeroizing::new)
            .map_err(|_| crate::CryptoError::Authentication)
    }
}

#[allow(clippy::result_unit_err)]
pub fn decrypt_frames(
    key: &[u8; 32],
    nonce: &[u8; 7],
    aad: &[u8],
    frames: &[u8],
) -> Result<Vec<u8>, ()> {
    let mut decryptor = FrameDecryptor::new(key, nonce);
    let mut output = Vec::new();
    let mut rest = frames;
    loop {
        if rest.len() < 4 {
            return Err(());
        }
        let len = u32::from_be_bytes(rest[..4].try_into().map_err(|_| ())?) as usize;
        rest = &rest[4..];
        if len == 0 || len > rest.len() {
            return Err(());
        }
        let (frame, tail) = rest.split_at(len);
        let plain = decryptor
            .open_frame(frame, aad, tail.is_empty())
            .map_err(|_| ())?;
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
    pub fn push(&mut self, mut data: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        while !data.is_empty() {
            let take = (FRAME_BYTES - self.buffer.len()).min(data.len());
            self.buffer.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buffer.len() == FRAME_BYTES {
                output.extend_from_slice(&self.flush_next());
            }
        }
        output
    }

    fn flush_next(&mut self) -> Vec<u8> {
        let encryptor = self.inner.as_mut().expect("encryptor");
        let sealed = encryptor
            .encrypt_next(Payload {
                msg: &self.buffer,
                aad: &self.aad,
            })
            .expect("attachment frame");
        self.buffer.zeroize();
        let mut frame = Vec::with_capacity(4 + sealed.len());
        frame.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        frame.extend_from_slice(&sealed);
        frame
    }

    /// Seal the final (possibly empty) frame.
    pub fn finish(mut self) -> Vec<u8> {
        let encryptor = self.inner.take().expect("encryptor");
        let sealed = encryptor
            .encrypt_last(Payload {
                msg: &self.buffer,
                aad: &self.aad,
            })
            .expect("attachment final frame");
        let mut frame = Vec::with_capacity(4 + sealed.len());
        frame.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        frame.extend_from_slice(&sealed);
        frame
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
            let frames = encrypt_frames(&key, &nonce, b"aad", &plaintext);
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
        let plaintext = vec![9u8; FRAME_BYTES * 2 + 17];
        let expected = encrypt_frames(&key, &nonce, b"aad", &plaintext);
        let mut encryptor = FrameEncryptor::new(&key, &nonce, b"aad");
        let mut frames = Vec::new();
        for part in plaintext.chunks(12345) {
            frames.extend_from_slice(&encryptor.push(part));
        }
        frames.extend_from_slice(&encryptor.finish());
        assert_eq!(frames, expected);
        assert_eq!(
            decrypt_frames(&key, &nonce, b"aad", &frames).unwrap(),
            plaintext
        );
    }

    #[test]
    fn stream_rejects_truncated_and_zero_frames() {
        let key = [3u8; 32];
        let nonce = [4u8; 7];
        assert!(decrypt_frames(&key, &nonce, b"aad", b"").is_err());
        assert!(decrypt_frames(&key, &nonce, b"aad", b"\x00\x00").is_err());
        assert!(decrypt_frames(&key, &nonce, b"aad", b"\x00\x00\x00\x00").is_err());
        let mut frames = encrypt_frames(&key, &nonce, b"aad", b"hello");
        frames.truncate(frames.len() - 1);
        assert!(decrypt_frames(&key, &nonce, b"aad", &frames).is_err());
    }

    #[test]
    fn stream_rejects_tampering() {
        let key = [3u8; 32];
        let nonce = [4u8; 7];
        let mut frames = encrypt_frames(&key, &nonce, b"aad", b"hello");
        let last = frames.len() - 1;
        frames[last] ^= 1;
        assert!(decrypt_frames(&key, &nonce, b"aad", &frames).is_err());
    }
}
