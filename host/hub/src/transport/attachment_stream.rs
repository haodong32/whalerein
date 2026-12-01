//! STREAM AEAD framing for attachment relay objects.

use chacha20poly1305::aead::generic_array::GenericArray;
use chacha20poly1305::aead::stream::{DecryptorBE32, EncryptorBE32, NewStream as _};
use chacha20poly1305::aead::Payload;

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

pub fn decrypt_frames(
    key: &[u8; 32],
    nonce: &[u8; 7],
    aad: &[u8],
    frames: &[u8],
) -> Result<Vec<u8>, ()> {
    let mut decryptor = DecryptorBE32::<chacha20poly1305::ChaCha20Poly1305>::new(
        GenericArray::from_slice(key),
        GenericArray::from_slice(nonce),
    );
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
        if tail.is_empty() {
            let plain = decryptor
                .decrypt_last(Payload { msg: frame, aad })
                .map_err(|_| ())?;
            output.extend_from_slice(&plain);
            return Ok(output);
        }
        let plain = decryptor
            .decrypt_next(Payload { msg: frame, aad })
            .map_err(|_| ())?;
        output.extend_from_slice(&plain);
        rest = tail;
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
            assert_eq!(decrypt_frames(&key, &nonce, b"aad", &frames).unwrap(), plaintext);
        }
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
