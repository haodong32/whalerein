//! Independently nonced AEAD for local encrypted storage.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit};

use crate::{CryptoError, NONCE_LEN};

pub fn seal_local(
    key: &[u8; 32],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<([u8; NONCE_LEN], Vec<u8>), CryptoError> {
    let mut nonce = [0; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|_| CryptoError::Randomness)?;
    let cipher = ChaCha20Poly1305::new(key.into());
    let ciphertext = cipher
        .encrypt(
            &nonce.into(),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| CryptoError::Authentication)?;
    Ok((nonce, ciphertext))
}

pub fn open_local(
    key: &[u8; 32],
    aad: &[u8],
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let nonce: &[u8; NONCE_LEN] = nonce.try_into().map_err(|_| CryptoError::InvalidNonce)?;
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher
        .decrypt(
            nonce.into(),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| CryptoError::Authentication)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_sealing_binds_aad_and_authenticates_ciphertext() {
        let key = [13; 32];
        let first = seal_local(&key, b"fixture-scope", b"fixture-payload").unwrap();
        let second = seal_local(&key, b"fixture-scope", b"fixture-payload").unwrap();
        assert!(first.0 != second.0);
        assert!(
            open_local(&key, b"fixture-scope", &first.0, &first.1).unwrap() == b"fixture-payload"
        );
        assert_eq!(
            open_local(&key, b"wrong", &first.0, &first.1),
            Err(CryptoError::Authentication)
        );
        assert_eq!(
            open_local(&key, b"fixture-scope", &[0], &first.1),
            Err(CryptoError::InvalidNonce)
        );
    }
}
