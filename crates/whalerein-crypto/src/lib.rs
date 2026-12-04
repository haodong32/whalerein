//! Cryptographic primitives and wire framing for the WhaleRein v1 suite.

#![forbid(unsafe_code)]

pub mod attachment_stream;
mod channel;
mod handshake;
mod identity;
mod local;
pub use local::{open_local, seal_local};

pub use channel::{
    decode_nonce, encode_nonce, event_aad, request_aad, ChannelRole, EventAad, RequestAad,
    SecureChannel, EVENT_AAD_DOMAIN, MAX_CHANNEL_AGE, MAX_DIRECTION_FRAMES, NONCE_COUNTER_OFFSET,
    NONCE_LEN, REPLAY_WINDOW, REQUEST_AAD_DOMAIN,
};
pub use handshake::{
    channel_prologue, pairing_prologue, self_status_prologue, AuthenticatedResponder,
    EphemeralSeed, EstablishedHandshake, IncomingHello, Initiator, Responder,
};

pub use identity::{
    HybridIdentity, HybridPublicKey, HybridSignature, IdentitySeed, LocalSealKey,
    HYBRID_PUBLIC_KEY_LEN, HYBRID_SIGNATURE_LEN,
};

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    #[error("invalid key")]
    InvalidKey,
    #[error("operating system randomness unavailable")]
    Randomness,
    #[error("authentication failed")]
    Authentication,
    #[error("invalid handshake frame")]
    InvalidHandshake,
    #[error("invalid attachment frame")]
    InvalidAttachmentFrame,
    #[error("peer fingerprint mismatch")]
    FingerprintMismatch,
    #[error("record nonce exhausted")]
    NonceExhausted,
    #[error("invalid record nonce")]
    InvalidNonce,
    #[error("replayed record")]
    Replay,
    #[error("stale record")]
    Stale,
    #[error("secure channel requires rotation")]
    RotationRequired,
}

/// Traffic keys in device-to-host and host-to-device wire order.
#[derive(zeroize::ZeroizeOnDrop)]
pub struct ChannelKeys {
    c2h: [u8; 32],
    h2c: [u8; 32],
}

impl ChannelKeys {
    #[cfg(feature = "protocol-testing")]
    pub fn from_split((c2h, h2c): ([u8; 32], [u8; 32])) -> Self {
        Self { c2h, h2c }
    }

    #[cfg(feature = "protocol-testing")]
    pub fn split_for_test(&self) -> ([u8; 32], [u8; 32]) {
        (self.c2h, self.h2c)
    }

    fn from_expanded(keys: &[u8; 64]) -> Self {
        let mut result = Self {
            c2h: [0; 32],
            h2c: [0; 32],
        };
        result.c2h.copy_from_slice(&keys[..32]);
        result.h2c.copy_from_slice(&keys[32..]);
        result
    }
}

/// Keep expanded keys out of long-lived stack and future frames. The bound
/// ensures the value in the box wipes itself before its allocation is freed.
struct HeapSecret<T: zeroize::ZeroizeOnDrop>(Box<T>);

impl<T: zeroize::ZeroizeOnDrop> HeapSecret<T> {
    fn new(value: T) -> Self {
        Self(Box::new(value))
    }
}

impl<T: zeroize::ZeroizeOnDrop> std::ops::Deref for HeapSecret<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: zeroize::ZeroizeOnDrop> zeroize::ZeroizeOnDrop for HeapSecret<T> {}

/// Replays the v1 deterministic fixture for repository protocol tooling.
#[cfg(feature = "protocol-testing")]
pub use handshake::vectors::verify as verify_v3_vectors;
