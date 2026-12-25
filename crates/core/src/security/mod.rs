//! Cryptography: device identity, SIGMA-I handshakes, secure channels and secrets.

pub mod channel;
pub(crate) mod device;
#[cfg(any(test, feature = "test-support"))]
mod handshake_fixture;
pub mod identity;
pub mod secrets;

pub use channel::{
    approval_digest, decode_frame, encode_frame, EventAad, RequestAad, SecureChannel,
};
#[cfg(any(test, feature = "test-support"))]
pub use handshake_fixture::HandshakeSession;
pub use identity::{
    load_device_identity, load_device_token, load_or_create_cache_key, store_device_identity,
    store_device_token, StaticIdentity,
};

/// Fingerprint of one hybrid public key, used as the user-visible trust
/// identity. The caller must pass exactly
/// [`whalerein_crypto::HYBRID_PUBLIC_KEY_LEN`] bytes of validated key material.
///
/// Malformed key bytes are an error, never the empty string: an empty
/// fingerprint reads as "no identity" and could silently become a comparison
/// default for a trust decision. Wire-fed key bytes must be length-validated
/// (and point-validated by the protocol owner) before they reach this helper.
pub fn fingerprint(public_key: &[u8]) -> Result<String, SecurityError> {
    whalerein_crypto::HybridPublicKey::try_from(public_key)
        .map(|key| key.fingerprint())
        .map_err(|_| SecurityError::InvalidKey)
}
#[cfg(unix)]
pub use secrets::FileSecretStore;
pub use secrets::{keys, MemorySecretStore, SecretError, SecretStore};

#[cfg(feature = "keyring")]
pub use secrets::KeyringSecretStore;

pub use whalerein_crypto::{channel_prologue, pairing_prologue};

/// Map one crypto failure onto the Core security boundary.
///
/// On the verification path `HybridPublicKey::verify` reports an undecodable
/// Ed25519 or ML-DSA key/signature half and a bad signature alike as
/// `CryptoError::Authentication`; `CryptoError::InvalidKey` remains reserved
/// for parsing and construction at the crypto boundary. Both classes are
/// fail-closed verification failures: neither can be treated as authentication
/// success or as a retryable credential problem. Core collapses every
/// `SecurityError` except channel mismatch into `CoreError::Security`, so
/// callers cannot branch on the internal distinction and both variants stay
/// equally closed, and a peer cannot steer a different error taxonomy or learn
/// which half failed.
impl From<whalerein_crypto::CryptoError> for SecurityError {
    fn from(error: whalerein_crypto::CryptoError) -> Self {
        use whalerein_crypto::CryptoError;
        match error {
            CryptoError::InvalidKey => Self::InvalidKey,
            CryptoError::InvalidNonce => Self::InvalidNonce,
            CryptoError::NonceExhausted => Self::NonceExhausted,
            CryptoError::Replay => Self::ReplayDetected,
            CryptoError::Stale => Self::StaleCounter,
            CryptoError::RotationRequired => Self::ChannelMismatch,
            CryptoError::InvalidHandshake | CryptoError::InvalidAttachmentFrame => {
                Self::InvalidMessage
            }
            CryptoError::Authentication | CryptoError::FingerprintMismatch => {
                Self::AuthenticationFailed
            }
            CryptoError::Randomness => Self::Crypto,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecurityError {
    #[error("cryptographic operation failed")]
    Crypto,
    #[error("invalid key material")]
    InvalidKey,
    #[error("invalid handshake state")]
    InvalidState,
    #[error("handshake is not complete")]
    HandshakeIncomplete,
    #[error("handshake is already complete")]
    HandshakeComplete,
    #[error("message authentication failed")]
    AuthenticationFailed,
    #[error("channel id does not match the active channel")]
    ChannelMismatch,
    #[error("invalid nonce")]
    InvalidNonce,
    #[error("record counter was already accepted")]
    ReplayDetected,
    #[error("record counter is older than the receive window")]
    StaleCounter,
    #[error("nonce counter exhausted; a fresh handshake is required")]
    NonceExhausted,
    #[error("invalid message")]
    InvalidMessage,
    #[error("secret storage failed: {0}")]
    Secret(#[from] SecretError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_file_secret_store_round_trips_and_rejects_public_directories() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let store = FileSecretStore::new(root.path().join("private"));
        assert_eq!(store.load("device-key").expect("missing store"), None);
        store.save("device-key", b"secret").expect("save");
        assert_eq!(
            store.load("device-key").expect("load").as_deref(),
            Some(b"secret".as_slice())
        );
        store.delete("device-key").expect("delete");
        assert_eq!(store.load("device-key").expect("load"), None);
        // Deleting an absent key and using an absent store are both no-ops.
        store.delete("device-key").expect("idempotent delete");
        assert!(FileSecretStore::new(root.path().join("absent"))
            .load("device-key")
            .expect("absent store")
            .is_none());

        // A store directory readable by another user must never be trusted.
        let public = root.path().join("public");
        std::fs::create_dir(&public).unwrap();
        std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o755)).unwrap();
        let public_store = FileSecretStore::new(&public);
        assert!(public_store.save("device-key", b"secret").is_err());
        assert!(public_store.load("device-key").is_err());
        assert!(public_store.delete("device-key").is_err());
    }

    #[test]
    fn verification_path_key_and_signature_failures_are_equally_fail_closed() {
        use whalerein_crypto::CryptoError;

        // An invalid point in a peer key and a bad signature are both failed
        // verification, not credentials that can be refreshed or retried into
        // success. Core must present them identically so no caller can treat a
        // malformed key as a weaker (or stronger) outcome than a bad signature.
        let invalid_key = crate::api::CoreError::from(SecurityError::from(CryptoError::InvalidKey));
        let bad_signature =
            crate::api::CoreError::from(SecurityError::from(CryptoError::Authentication));
        for error in [&invalid_key, &bad_signature] {
            assert!(
                matches!(error, crate::api::CoreError::Security(_)),
                "verification failures must stay inside the security boundary: {error:?}"
            );
            assert_eq!(error.code(), "security_error");
            assert!(!error.is_retryable_transport());
            assert!(!matches!(
                error,
                crate::api::CoreError::AuthenticationRequired | crate::api::CoreError::Revoked
            ));
        }
        assert_eq!(invalid_key.code(), bad_signature.code());
    }

    #[test]
    fn malformed_public_key_bytes_are_rejected_instead_of_producing_an_empty_fingerprint() {
        // A fingerprint is a trust identity. Malformed key bytes must be an
        // explicit failure, never the empty string ("no fingerprint" reads as a
        // missing identity and can silently become a comparison default).
        assert!(matches!(
            fingerprint(&[0u8; 3]),
            Err(SecurityError::InvalidKey)
        ));
        assert!(matches!(fingerprint(&[]), Err(SecurityError::InvalidKey)));
        // A length-valid blob is hashed as-is; point validity is `verify`'s job,
        // so the helper stays a pure identity hash of validated key bytes.
        let identity = StaticIdentity::generate();
        assert_eq!(
            fingerprint(identity.public_key()).expect("validated local key"),
            whalerein_crypto::HybridPublicKey::try_from(identity.public_key().as_slice())
                .unwrap()
                .fingerprint()
        );
    }

    #[test]
    fn uses_exact_pairing_and_channel_prologues() {
        assert_eq!(
            pairing_prologue("host", "hash", "claim"),
            "whalerein/v1/pairing|host|hash|claim"
        );
        assert_eq!(
            channel_prologue("host", "device", "nego"),
            "whalerein/v1/channel|host|device|nego"
        );
    }
}
