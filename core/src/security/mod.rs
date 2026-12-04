//! Cryptography: device identity, Noise XX, secure channels and secrets.

pub mod channel;
pub(crate) mod device;
#[cfg(any(test, feature = "test-support", feature = "protocol-testing"))]
mod handshake_fixture;
pub mod identity;
pub mod secrets;

pub use channel::{
    approval_digest, decode_frame, encode_frame, EventAad, RequestAad, SecureChannel,
};
#[cfg(any(test, feature = "test-support", feature = "protocol-testing"))]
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
