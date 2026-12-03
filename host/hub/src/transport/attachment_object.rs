//! Durable attachment object cache encoding.
//!
//! The Host keeps one uploaded relay object per attachment occurrence so a
//! second `AttachmentOpen` never uploads the same ciphertext again, even after
//! a restart. The object key is returned to the client over the encrypted
//! control channel only; at rest it is sealed with a key derived from the
//! durable Host identity, and the cache key is bound as AEAD associated data.
//!
//! The stored metadata is the protobuf `AttachmentMetadata` with the session
//! cleared and the plaintext object key removed, then AEAD-sealed with the same
//! identity-derived key and bound to the exact cache key and Access object id.
//! A database writer can therefore neither read nor alter the media type, name,
//! size, expiry or object id. The 32-byte object key has its own sealed
//! envelope. Everything a cache hit needs (payload reference, nonce, frame
//! sizes, plaintext digest and byte counts) travels in the metadata blob.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use prost::Message as _;
use sha2::Digest as _;

use super::crypto::HostIdentity;

/// Domain separating the attachment object cache from every other identity use.
const KEY_DOMAIN: &[u8] = b"whalerein/hub/attachment-object/v1";
/// Domain and version of one sealed key envelope.
const SEAL_AAD_PREFIX: &str = "whalerein/hub/attachment-object/v1";
const SEAL_VERSION: u8 = 1;
/// Domain of the sealed metadata envelope. The cache key and object id are
/// bound as associated data so a database writer cannot swap either.
const METADATA_AAD_PREFIX: &str = "whalerein/hub/attachment-object-metadata/v2";
const NONCE_LEN: usize = 12;

/// A sealed key could not be opened or decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ObjectCacheError {
    #[error("sealed attachment key is malformed")]
    Malformed,
    #[error("sealed attachment key failed authentication")]
    Authentication,
}

/// Derive the cache sealing key from the durable Host private key.
fn sealing_key(identity: &HostIdentity) -> [u8; 32] {
    let mut hasher = sha2::Sha256::new();
    sha2::Digest::update(&mut hasher, KEY_DOMAIN);
    sha2::Digest::update(&mut hasher, identity.private_key());
    hasher.finalize().into()
}

/// Bind the sealed key to its exact cache key.
fn seal_aad(cache_key: &str) -> Vec<u8> {
    format!("{SEAL_AAD_PREFIX}|{cache_key}").into_bytes()
}

/// Seal one 32-byte object key for durable storage.
pub fn seal_key(identity: &HostIdentity, cache_key: &str, key: &[u8; 32]) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new((&sealing_key(identity)).into());
    let mut nonce = [0u8; NONCE_LEN];
    crate::util::fill_random(&mut nonce);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: key,
                aad: &seal_aad(cache_key),
            },
        )
        .expect("attachment key encrypt");
    let mut sealed = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
    sealed.push(SEAL_VERSION);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    sealed
}

/// Open one sealed object key, authenticating the cache key binding.
pub fn open_key(
    identity: &HostIdentity,
    cache_key: &str,
    sealed: &[u8],
) -> Result<[u8; 32], ObjectCacheError> {
    if sealed.len() != 1 + NONCE_LEN + 32 + 16 || sealed[0] != SEAL_VERSION {
        return Err(ObjectCacheError::Malformed);
    }
    let cipher = ChaCha20Poly1305::new((&sealing_key(identity)).into());
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&sealed[1..1 + NONCE_LEN]),
            Payload {
                msg: &sealed[1 + NONCE_LEN..],
                aad: &seal_aad(cache_key),
            },
        )
        .map_err(|_| ObjectCacheError::Authentication)?;
    plaintext
        .try_into()
        .map_err(|_| ObjectCacheError::Malformed)
}

fn metadata_aad(cache_key: &str, object_id: &str) -> Vec<u8> {
    format!("{METADATA_AAD_PREFIX}|{cache_key}|{object_id}").into_bytes()
}

fn stored_plaintext(
    metadata: &whalerein_proto::AttachmentMetadata,
) -> Result<Vec<u8>, ObjectCacheError> {
    let mut stored = metadata.clone();
    stored.session = None;
    if let Some(object) = stored.object.as_mut() {
        object.key.clear();
    } else {
        return Err(ObjectCacheError::Malformed);
    }
    Ok(stored.encode_to_vec())
}

/// Seal the complete metadata blob for durable storage.
///
/// A database writer can neither read the media type, name, size or object id
/// nor alter them: every field is authenticated with the Host identity and
/// bound to the exact cache key and Access object id. The plaintext object key
/// stays in its separate `key_sealed` envelope.
pub fn seal_metadata(
    identity: &HostIdentity,
    cache_key: &str,
    object_id: &str,
    metadata: &whalerein_proto::AttachmentMetadata,
) -> Result<Vec<u8>, ObjectCacheError> {
    let plaintext = stored_plaintext(metadata)?;
    let cipher = ChaCha20Poly1305::new((&sealing_key(identity)).into());
    let mut nonce = [0u8; NONCE_LEN];
    crate::util::fill_random(&mut nonce);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plaintext,
                aad: &metadata_aad(cache_key, object_id),
            },
        )
        .map_err(|_| ObjectCacheError::Authentication)?;
    let mut sealed = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
    sealed.push(SEAL_VERSION);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// Open one sealed metadata blob and restore the unsealed object key.
pub fn open_metadata(
    identity: &HostIdentity,
    cache_key: &str,
    object_id: &str,
    sealed: &[u8],
    key: [u8; 32],
) -> Result<whalerein_proto::AttachmentMetadata, ObjectCacheError> {
    if sealed.len() <= 1 + NONCE_LEN || sealed[0] != SEAL_VERSION {
        return Err(ObjectCacheError::Malformed);
    }
    let cipher = ChaCha20Poly1305::new((&sealing_key(identity)).into());
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&sealed[1..1 + NONCE_LEN]),
            Payload {
                msg: &sealed[1 + NONCE_LEN..],
                aad: &metadata_aad(cache_key, object_id),
            },
        )
        .map_err(|_| ObjectCacheError::Authentication)?;
    let mut metadata = whalerein_proto::AttachmentMetadata::decode(plaintext.as_slice())
        .map_err(|_| ObjectCacheError::Malformed)?;
    let object = metadata
        .object
        .as_mut()
        .ok_or(ObjectCacheError::Malformed)?;
    object.key = key.to_vec();
    Ok(metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_proto::{AttachmentMetadata, AttachmentObject, PayloadReference};

    fn metadata(key: &[u8]) -> AttachmentMetadata {
        AttachmentMetadata {
            session: Some(whalerein_proto::SessionKey {
                host_id: "host-1".into(),
                session_id: "session".into(),
            }),
            attachment_ref: "ref".into(),
            media_type: "text/plain".into(),
            name: "note.txt".into(),
            size: 5,
            policy: None,
            transfer_id: "transfer".into(),
            expires_at_unix_ms: 42,
            object: Some(AttachmentObject {
                object: Some(PayloadReference {
                    object_id: "0123456789abcdef0123456789abcdef".into(),
                    owner_node_id: "access".into(),
                    ciphertext_bytes: 21,
                    sha256: vec![9; 32],
                    expires_at_unix_ms: 42,
                    purpose: 4,
                }),
                key: key.to_vec(),
                nonce: vec![7; 7],
                plaintext_sha256: vec![8; 32],
                plaintext_bytes: 5,
            }),
        }
    }

    #[test]
    fn sealed_key_round_trips_and_is_bound_to_the_cache_key() {
        let identity = HostIdentity::from_private([3u8; 32]).unwrap();
        let key = [4u8; 32];
        let sealed = seal_key(&identity, "cache-a", &key);
        assert_eq!(open_key(&identity, "cache-a", &sealed).unwrap(), key);
        assert_ne!(sealed, key.to_vec());
        assert_eq!(
            open_key(&identity, "cache-b", &sealed),
            Err(ObjectCacheError::Authentication)
        );
        let other = HostIdentity::from_private([5u8; 32]).unwrap();
        assert_eq!(
            open_key(&other, "cache-a", &sealed),
            Err(ObjectCacheError::Authentication)
        );
    }

    #[test]
    fn malformed_envelopes_are_rejected() {
        let identity = HostIdentity::from_private([3u8; 32]).unwrap();
        assert_eq!(
            open_key(&identity, "cache", &[]),
            Err(ObjectCacheError::Malformed)
        );
        assert_eq!(
            open_key(&identity, "cache", &[2u8; 61]),
            Err(ObjectCacheError::Malformed)
        );
        let mut sealed = seal_key(&identity, "cache", &[4u8; 32]);
        sealed[0] = 9;
        assert_eq!(
            open_key(&identity, "cache", &sealed),
            Err(ObjectCacheError::Malformed)
        );
    }

    #[test]
    fn stored_metadata_never_contains_the_plaintext_key_or_session() {
        let identity = HostIdentity::from_private([3u8; 32]).unwrap();
        let key = [4u8; 32];
        let object_id = "0123456789abcdef0123456789abcdef";
        let sealed = seal_metadata(&identity, "cache-a", object_id, &metadata(&key)).unwrap();
        assert!(!sealed.windows(key.len()).any(|window| window == key));
        let decoded = open_metadata(&identity, "cache-a", object_id, &sealed, key).expect("decode");
        assert!(decoded.session.is_none());
        assert_eq!(decoded.object.unwrap().key, key.to_vec());
    }

    #[test]
    fn sealed_metadata_rejects_tampering_and_rebinding() {
        let identity = HostIdentity::from_private([3u8; 32]).unwrap();
        let key = [4u8; 32];
        let object_id = "0123456789abcdef0123456789abcdef";
        let sealed = seal_metadata(&identity, "cache-a", object_id, &metadata(&key)).unwrap();
        let mut tampered = sealed.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert_eq!(
            open_metadata(&identity, "cache-a", object_id, &tampered, key),
            Err(ObjectCacheError::Authentication)
        );
        assert_eq!(
            open_metadata(&identity, "cache-b", object_id, &sealed, key),
            Err(ObjectCacheError::Authentication)
        );
        assert_eq!(
            open_metadata(
                &identity,
                "cache-a",
                "ffffffffffffffffffffffffffffffff",
                &sealed,
                key,
            ),
            Err(ObjectCacheError::Authentication)
        );
        let other = HostIdentity::from_private([5u8; 32]).unwrap();
        assert_eq!(
            open_metadata(&other, "cache-a", object_id, &sealed, key),
            Err(ObjectCacheError::Authentication)
        );
        assert_eq!(
            open_metadata(&identity, "cache-a", object_id, &[0u8; 3], key),
            Err(ObjectCacheError::Malformed)
        );
    }
}
