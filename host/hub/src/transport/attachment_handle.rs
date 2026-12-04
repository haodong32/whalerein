//! Stateless attachment capabilities.
//!
//! A handle seals the native reference together with its exact authority,
//! instance, session and device scope. The Host derives the AEAD key from its
//! durable identity, so handles survive restarts and never need a registry.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::transport::crypto::HostIdentity;
use crate::types::NativeAttachmentRef;

const DOMAIN: &[u8] = b"whalerein/attachment/v1";
const VERSION: u8 = 1;
const NONCE_LEN: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentScope {
    pub host_id: String,
    pub authority: String,
    pub instance: String,
    pub session: String,
    pub device: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentHandleError {
    Malformed,
    Authentication,
    Expired,
    ScopeMismatch,
}

#[derive(Serialize, Deserialize)]
struct Claims {
    host_id: String,
    authority: String,
    instance: String,
    session: String,
    device: String,
    expires_at_unix_ms: i64,
    native: NativeAttachmentRef,
}

fn key(identity: &HostIdentity) -> zeroize::Zeroizing<[u8; 32]> {
    let mut hasher = sha2::Sha256::new();
    sha2::Digest::update(&mut hasher, DOMAIN);
    sha2::Digest::update(&mut hasher, identity.local_seal_key());
    zeroize::Zeroizing::new(hasher.finalize().into())
}

pub fn seal(
    identity: &HostIdentity,
    scope: &AttachmentScope,
    native: &NativeAttachmentRef,
    expires_at_unix_ms: i64,
) -> String {
    let claims = Claims {
        host_id: scope.host_id.clone(),
        authority: scope.authority.clone(),
        instance: scope.instance.clone(),
        session: scope.session.clone(),
        device: scope.device.clone(),
        expires_at_unix_ms,
        native: native.clone(),
    };
    let plaintext = serde_json::to_vec(&claims).expect("attachment claims serialize");
    let cipher = ChaCha20Poly1305::new((&*key(identity)).into());
    let mut nonce = [0u8; NONCE_LEN];
    crate::util::fill_random(&mut nonce);
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: &plaintext,
                aad: DOMAIN,
            },
        )
        .expect("attachment claims encrypt");
    let mut bytes = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
    bytes.push(VERSION);
    bytes.extend_from_slice(&nonce);
    bytes.extend_from_slice(&ciphertext);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_claims(identity: &HostIdentity, handle: &str) -> Result<Claims, AttachmentHandleError> {
    let bytes = URL_SAFE_NO_PAD
        .decode(handle)
        .map_err(|_| AttachmentHandleError::Malformed)?;
    if bytes.len() <= 1 + NONCE_LEN || bytes[0] != VERSION {
        return Err(AttachmentHandleError::Malformed);
    }
    let nonce = Nonce::from_slice(&bytes[1..1 + NONCE_LEN]);
    let cipher = ChaCha20Poly1305::new((&*key(identity)).into());
    let plaintext = cipher
        .decrypt(
            nonce,
            Payload {
                msg: &bytes[1 + NONCE_LEN..],
                aad: DOMAIN,
            },
        )
        .map_err(|_| AttachmentHandleError::Authentication)?;
    serde_json::from_slice(&plaintext).map_err(|_| AttachmentHandleError::Malformed)
}

pub fn open(
    identity: &HostIdentity,
    handle: &str,
    scope: &AttachmentScope,
    now_unix_ms: i64,
) -> Result<NativeAttachmentRef, AttachmentHandleError> {
    let claims = decode_claims(identity, handle)?;
    if claims.expires_at_unix_ms <= now_unix_ms {
        return Err(AttachmentHandleError::Expired);
    }
    if claims.host_id != scope.host_id
        || claims.authority != scope.authority
        || claims.instance != scope.instance
        || claims.session != scope.session
        || claims.device != scope.device
    {
        return Err(AttachmentHandleError::ScopeMismatch);
    }
    Ok(claims.native)
}

/// Decode one handle's expiry for the TTL consistency tests.
#[cfg(test)]
pub(crate) fn expiry_for_test(identity: &HostIdentity, handle: &str) -> Option<i64> {
    decode_claims(identity, handle)
        .ok()
        .map(|claims| claims.expires_at_unix_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> AttachmentScope {
        AttachmentScope {
            host_id: "host".into(),
            authority: "authority".into(),
            instance: "instance".into(),
            session: "session".into(),
            device: "device".into(),
        }
    }

    fn native() -> NativeAttachmentRef {
        NativeAttachmentRef {
            attachment_id: "private".into(),
            media_type: "image/png".into(),
            width: None,
            height: None,
            bytes: None,
            name: None,
        }
    }

    #[test]
    fn richer_references_roundtrip_with_bounded_growth() {
        let identity = HostIdentity::generate();
        // Widest identifiers the Host may bind into one handle.
        let wide = AttachmentScope {
            host_id: "h".repeat(200),
            authority: "a".repeat(128),
            instance: "i".repeat(32),
            session: "s".repeat(32),
            device: "d".repeat(128),
        };
        let rich = NativeAttachmentRef {
            attachment_id: format!("sha256:{}", "a".repeat(64)),
            media_type: "image/png".into(),
            width: Some(4096),
            height: Some(2160),
            bytes: Some(9_000_000),
            // The parser caps a display name at 128 characters.
            name: Some("n".repeat(128)),
        };
        let handle = seal(&identity, &wide, &rich, 10_000);
        assert_eq!(open(&identity, &handle, &wide, 1_000).unwrap(), rich);
        // Claims stay a bounded JSON document, so widening the native reference
        // adds a fixed amount instead of an unbounded payload. Keep the sealed
        // handle inside the opaque reference wire bound.
        let limit = whalerein_proto::IdKind::Attachment.max_bytes();
        assert!(
            handle.len() <= limit,
            "sealed attachment handle grew to {} bytes",
            handle.len()
        );
    }

    #[test]
    fn roundtrips_and_binds_the_scope() {
        let identity = HostIdentity::generate();
        let handle = seal(&identity, &scope(), &native(), 10_000);
        assert_eq!(open(&identity, &handle, &scope(), 1_000).unwrap(), native());
        let mut other = scope();
        other.device = "other".into();
        assert_eq!(
            open(&identity, &handle, &other, 1_000),
            Err(AttachmentHandleError::ScopeMismatch)
        );
    }

    #[test]
    fn roundtrips_after_a_host_restart() {
        let identity = HostIdentity::generate();
        let restarted = HostIdentity::from_private(*identity.private_key()).unwrap();
        let handle = seal(&identity, &scope(), &native(), 10_000);
        assert_eq!(
            open(&restarted, &handle, &scope(), 1_000).unwrap(),
            native()
        );
    }

    #[test]
    fn rejects_tampering_and_expiry() {
        let identity = HostIdentity::generate();
        let handle = seal(&identity, &scope(), &native(), 10_000);
        let mut bytes = handle.into_bytes();
        let last = bytes.len() - 1;
        bytes[last] = if bytes[last] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        assert!(matches!(
            open(&identity, &tampered, &scope(), 1_000),
            Err(AttachmentHandleError::Authentication) | Err(AttachmentHandleError::Malformed)
        ));
        let handle = seal(&identity, &scope(), &native(), 10_000);
        assert_eq!(
            open(&identity, &handle, &scope(), 10_000),
            Err(AttachmentHandleError::Expired)
        );
    }

    #[test]
    fn rejects_a_foreign_key() {
        let identity = HostIdentity::generate();
        let other = HostIdentity::generate();
        let handle = seal(&identity, &scope(), &native(), 10_000);
        assert_eq!(
            open(&other, &handle, &scope(), 1_000),
            Err(AttachmentHandleError::Authentication)
        );
    }
}
