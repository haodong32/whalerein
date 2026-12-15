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

pub fn fingerprint(public_key: &[u8]) -> String {
    whalerein_crypto::HybridPublicKey::try_from(public_key)
        .map(|key| key.fingerprint())
        .unwrap_or_default()
}
#[cfg(unix)]
pub use secrets::FileSecretStore;
pub use secrets::{keys, MemorySecretStore, SecretError, SecretStore};

#[cfg(feature = "keyring")]
pub use secrets::KeyringSecretStore;

pub use whalerein_crypto::{channel_prologue, pairing_prologue};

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
