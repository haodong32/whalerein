use std::collections::BTreeSet;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use sha2::{Digest as _, Sha256};

use super::{ErrorCode, HostIdentity};

const DOMAIN: &[u8] = b"whalerein/question-cursor/v1";
const GENERATION_BYTES: usize = 8;
const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const ID_BYTES: usize = 16;
const MAX_IDS: usize = 1024;
const MAX_SEALED_BYTES: usize = GENERATION_BYTES + NONCE_BYTES + TAG_BYTES + ID_BYTES * MAX_IDS;

/// Remember the delivered IDs, since a source may remove the last item on a
/// page before the caller resumes. The caller can retry the same cursor, even
/// after a Host restart, without a server-side pagination session.
#[derive(Default)]
pub(super) struct Delivered(BTreeSet<[u8; ID_BYTES]>);

impl Delivered {
    pub fn open(
        identity: &HostIdentity,
        scope: &[u8; 32],
        encoded: &str,
    ) -> Result<Self, (ErrorCode, String)> {
        if encoded.is_empty() {
            return Ok(Self::default());
        }
        if encoded.len() > (MAX_SEALED_BYTES * 4).div_ceil(3) {
            return Err(invalid());
        }
        let sealed = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
        if sealed.len() < GENERATION_BYTES + NONCE_BYTES + TAG_BYTES + ID_BYTES {
            return Err(invalid());
        }
        let (generation, sealed) = sealed.split_at(GENERATION_BYTES);
        if generation != key_generation(identity) {
            return Err((
                ErrorCode::SnapshotRequired,
                "question continuation belongs to an older Host key".into(),
            ));
        }
        let (nonce, ciphertext) = sealed.split_at(NONCE_BYTES);
        let plaintext = cipher(identity)
            .decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad: scope,
                },
            )
            .map_err(|_| invalid())?;
        let ids = plaintext.chunks_exact(ID_BYTES);
        if !ids.remainder().is_empty() || ids.len() > MAX_IDS {
            return Err(invalid());
        }
        Ok(Self(
            ids.map(|id| id.try_into().expect("fixed question id size"))
                .collect(),
        ))
    }

    pub fn contains(&self, id: &[u8; ID_BYTES]) -> bool {
        self.0.contains(id)
    }

    pub fn insert(&mut self, id: [u8; ID_BYTES]) {
        self.0.insert(id);
    }

    pub fn seal(
        &self,
        identity: &HostIdentity,
        scope: &[u8; 32],
    ) -> Result<String, (ErrorCode, String)> {
        if self.0.len() > MAX_IDS {
            return Err((
                ErrorCode::PayloadTooLarge,
                "question continuation too large".into(),
            ));
        }
        let plaintext: Vec<_> = self.0.iter().flatten().copied().collect();
        let mut nonce = [0; NONCE_BYTES];
        crate::util::fill_random(&mut nonce);
        let ciphertext = cipher(identity)
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plaintext,
                    aad: scope,
                },
            )
            .map_err(|_| {
                (
                    ErrorCode::Internal,
                    "could not seal question continuation".into(),
                )
            })?;
        let mut sealed = key_generation(identity).to_vec();
        sealed.extend(nonce);
        sealed.extend(ciphertext);
        Ok(URL_SAFE_NO_PAD.encode(sealed))
    }
}

fn key_generation(identity: &HostIdentity) -> [u8; GENERATION_BYTES] {
    Sha256::digest(identity.public_key())[..GENERATION_BYTES]
        .try_into()
        .expect("fixed generation size")
}

fn cipher(identity: &HostIdentity) -> ChaCha20Poly1305 {
    let mut hasher = Sha256::new();
    hasher.update(DOMAIN);
    hasher.update(identity.local_seal_key());
    let key = zeroize::Zeroizing::new(<[u8; 32]>::from(hasher.finalize()));
    ChaCha20Poly1305::new((&*key).into())
}

pub(super) fn invalid() -> (ErrorCode, String) {
    (
        ErrorCode::InvalidArgument,
        "invalid question continuation".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_delivered_ids_to_host_and_grant_scope_across_restarts() {
        let identity = HostIdentity::generate();
        let scope = [1; 32];
        let mut delivered = Delivered::open(&identity, &scope, "").unwrap();
        delivered.insert([7; 16]);
        let sealed = delivered.seal(&identity, &scope).unwrap();
        let restarted = HostIdentity::from_private(*identity.private_key()).unwrap();
        let loaded = Delivered::open(&restarted, &scope, &sealed).unwrap();
        assert!(loaded.contains(&[7; 16]));
        assert!(!loaded.contains(&[8; 16]));
        assert!(matches!(
            Delivered::open(&HostIdentity::generate(), &scope, &sealed),
            Err((ErrorCode::SnapshotRequired, _))
        ));
        assert!(Delivered::open(&restarted, &[2; 32], &sealed).is_err());

        let mut changed = URL_SAFE_NO_PAD.decode(sealed).unwrap();
        changed[GENERATION_BYTES + NONCE_BYTES] ^= 1;
        assert!(Delivered::open(&restarted, &scope, &URL_SAFE_NO_PAD.encode(changed)).is_err());
        assert!(Delivered::open(&restarted, &scope, ".").is_err());
        assert!(Delivered::open(&restarted, &scope, "AAAA").is_err());
    }

    #[test]
    fn bounds_cursor_state_on_both_sides_of_the_wire() {
        let identity = HostIdentity::generate();
        let scope = [1; 32];
        let mut delivered = Delivered::default();
        for number in 0..MAX_IDS as u128 {
            delivered.insert(number.to_be_bytes());
        }
        let full = delivered.seal(&identity, &scope).unwrap();
        assert!(Delivered::open(&identity, &scope, &full).is_ok());
        assert!(Delivered::open(&identity, &scope, &(full + "A")).is_err());
        delivered.insert((MAX_IDS as u128).to_be_bytes());
        assert_eq!(
            delivered.seal(&identity, &scope).unwrap_err().0,
            ErrorCode::PayloadTooLarge
        );
    }
}
