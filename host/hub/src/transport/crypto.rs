//! Host-side Noise XX and application channel framing.
//!
//! The Host is always the Noise responder. Pairing and channel handshakes use
//! `Noise_XX_25519_ChaChaPoly_SHA256` with an explicit prologue; post-handshake
//! frames use the Noise Split keys with the v2 wire domains and a monotonic
//! counter in the nonce.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use sha2::Digest as _;
use snow::params::NoiseParams;
use snow::{Builder, HandshakeState};
use whalerein_proto::{EncryptedFrame, RequestKind};

pub const NOISE_PROTOCOL: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
pub const REQUEST_AAD_DOMAIN: &str = "whalerein/v2/request";
pub const EVENT_AAD_DOMAIN: &str = "whalerein/v2/event";
pub const NONCE_LEN: usize = 12;
const NONCE_COUNTER_OFFSET: usize = 4;
const REPLAY_WINDOW: u64 = 128;

pub fn pairing_prologue(host_id: &str, token_hash_hex: &str, claim_id: &str) -> String {
    format!("whalerein/v1/pairing|{host_id}|{token_hash_hex}|{claim_id}")
}

pub fn channel_prologue(host_id: &str, device_id: &str, channel_id: &str) -> String {
    format!("whalerein/v2/channel|{host_id}|{device_id}|{channel_id}")
}

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("cryptographic operation failed")]
    Crypto,
    #[error("invalid key material")]
    InvalidKey,
    #[error("handshake is complete")]
    HandshakeComplete,
    #[error("handshake is incomplete")]
    HandshakeIncomplete,
    #[error("message authentication failed")]
    AuthenticationFailed,
    #[error("frame channel does not match")]
    ChannelMismatch,
    #[error("invalid nonce")]
    InvalidNonce,
    #[error("replayed frame")]
    Replay,
    #[error("stale frame")]
    Stale,
}

/// The Host's static Noise identity. The private key stays inside this type.
#[derive(Clone)]
pub struct HostIdentity {
    private: [u8; 32],
    public: [u8; 32],
    signing: ed25519_dalek::SigningKey,
}

impl HostIdentity {
    pub fn from_private(private: [u8; 32]) -> Result<Self, CryptoError> {
        let secret = x25519_dalek::StaticSecret::from(private);
        let public = x25519_dalek::PublicKey::from(&secret).to_bytes();
        let signing = ed25519_dalek::SigningKey::from_bytes(&private);
        Ok(Self {
            private,
            public,
            signing,
        })
    }

    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        crate::util::fill_random(&mut bytes);
        Self::from_private(bytes).expect("generated key")
    }

    pub fn public_key(&self) -> &[u8; 32] {
        &self.public
    }

    /// Export the private key for owner-controlled secure storage.
    pub fn private_key(&self) -> &[u8; 32] {
        &self.private
    }

    pub fn fingerprint(&self) -> String {
        let mut hasher = sha2::Sha256::new();
        sha2::Digest::update(&mut hasher, self.public);
        hex::encode(hasher.finalize())
    }

    /// Ed25519 public key registered on the authenticated MQTT session.
    pub fn authorization_public_key(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    /// Sign a Host-origin HTTP authorization message.
    pub fn sign_authorization(&self, message: &[u8]) -> [u8; 64] {
        use ed25519_dalek::Signer as _;
        self.signing.sign(message).to_bytes()
    }

    fn session(&self, prologue: &str) -> Result<NoiseSession, CryptoError> {
        let params: NoiseParams = NOISE_PROTOCOL.parse().map_err(|_| CryptoError::Crypto)?;
        let state = Builder::new(params)
            .local_private_key(&self.private)
            .prologue(prologue.as_bytes())
            .build_responder()
            .map_err(|_| CryptoError::Crypto)?;
        Ok(NoiseSession { state })
    }
}

/// One in-progress Noise handshake.
pub struct NoiseSession {
    state: HandshakeState,
}

impl NoiseSession {
    pub fn read(&mut self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if self.state.is_handshake_finished() {
            return Err(CryptoError::HandshakeComplete);
        }
        let mut payload = vec![0u8; message.len()];
        let len = self
            .state
            .read_message(message, &mut payload)
            .map_err(|_| CryptoError::AuthenticationFailed)?;
        payload.truncate(len);
        Ok(payload)
    }

    pub fn write(&mut self, payload: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if self.state.is_handshake_finished() {
            return Err(CryptoError::HandshakeComplete);
        }
        let mut message = vec![0u8; 65_535];
        let len = self
            .state
            .write_message(payload, &mut message)
            .map_err(|_| CryptoError::Crypto)?;
        message.truncate(len);
        Ok(message)
    }

    pub fn finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    pub fn remote_static(&self) -> Option<[u8; 32]> {
        self.state
            .get_remote_static()
            .and_then(|key| key.try_into().ok())
    }

    /// Consume the handshake and return the directional application keys.
    pub fn finish(mut self) -> Result<ChannelKeys, CryptoError> {
        if !self.state.is_handshake_finished() {
            return Err(CryptoError::HandshakeIncomplete);
        }
        let (c2h, h2c) = self.state.dangerously_get_raw_split();
        Ok(ChannelKeys { c2h, h2c })
    }
}

impl HostIdentity {
    pub fn begin(&self, prologue: &str) -> Result<NoiseSession, CryptoError> {
        self.session(prologue)
    }
}

#[derive(Clone)]
pub struct ChannelKeys {
    c2h: [u8; 32],
    h2c: [u8; 32],
}

impl std::fmt::Debug for ChannelKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChannelKeys(..)")
    }
}

impl ChannelKeys {
    pub fn new(c2h: [u8; 32], h2c: [u8; 32]) -> Self {
        Self { c2h, h2c }
    }

    #[cfg(test)]
    pub fn c2h_for_test(&self) -> [u8; 32] {
        self.c2h
    }

    #[cfg(test)]
    pub fn h2c_for_test(&self) -> [u8; 32] {
        self.h2c
    }
}

#[derive(Default)]
struct ReceiveWindow {
    highest: Option<u64>,
    seen: u128,
}

impl ReceiveWindow {
    fn classify(&self, counter: u64) -> Result<(), CryptoError> {
        let Some(highest) = self.highest else {
            return Ok(());
        };
        if counter > highest {
            return Ok(());
        }
        let delta = highest - counter;
        if delta >= REPLAY_WINDOW {
            return Err(CryptoError::Stale);
        }
        if self.seen & (1u128 << delta) != 0 {
            return Err(CryptoError::Replay);
        }
        Ok(())
    }

    fn record(&mut self, counter: u64) {
        match self.highest {
            None => {
                self.highest = Some(counter);
                self.seen = 1;
            }
            Some(highest) if counter > highest => {
                let shift = counter - highest;
                self.seen = if shift >= 128 {
                    1
                } else {
                    (self.seen << shift) | 1
                };
                self.highest = Some(counter);
            }
            Some(highest) => {
                let delta = highest - counter;
                if delta < 128 {
                    self.seen |= 1u128 << delta;
                }
            }
        }
    }
}

/// One authenticated application channel.
pub struct SecureChannel {
    channel_id: String,
    keys: ChannelKeys,
    send_request: std::sync::atomic::AtomicU64,
    send_event: std::sync::atomic::AtomicU64,
    recv_request: std::sync::Mutex<ReceiveWindow>,
}

impl SecureChannel {
    pub fn new(channel_id: impl Into<String>, keys: ChannelKeys) -> Self {
        Self {
            channel_id: channel_id.into(),
            keys,
            send_request: std::sync::atomic::AtomicU64::new(0),
            send_event: std::sync::atomic::AtomicU64::new(0),
            recv_request: std::sync::Mutex::new(ReceiveWindow::default()),
        }
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    /// Open one device-to-host request frame.
    pub fn open_request(&self, frame: &EncryptedFrame, aad: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if frame.channel_id != self.channel_id {
            return Err(CryptoError::ChannelMismatch);
        }
        let counter = decode_nonce(&frame.nonce)?;
        let mut window = self
            .recv_request
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        window.classify(counter)?;
        let cipher = ChaCha20Poly1305::new_from_slice(&self.keys.c2h)
            .map_err(|_| CryptoError::InvalidKey)?;
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&frame.nonce),
                Payload {
                    msg: &frame.ciphertext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::AuthenticationFailed)?;
        window.record(counter);
        Ok(plaintext)
    }

    /// Seal one host-to-device response frame.
    pub fn seal_response(
        &self,
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<EncryptedFrame, CryptoError> {
        let counter = self
            .send_request
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.seal(&self.keys.h2c, counter, aad, plaintext)
    }

    /// Seal one host-to-device event frame on its own counter.
    pub fn seal_event(&self, aad: &[u8], plaintext: &[u8]) -> Result<EncryptedFrame, CryptoError> {
        let counter = self
            .send_event
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.seal(&self.keys.h2c, counter, aad, plaintext)
    }

    fn seal(
        &self,
        key: &[u8; 32],
        counter: u64,
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<EncryptedFrame, CryptoError> {
        let cipher = ChaCha20Poly1305::new_from_slice(key).map_err(|_| CryptoError::InvalidKey)?;
        let nonce = encode_nonce(counter);
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::Crypto)?;
        Ok(EncryptedFrame {
            channel_id: self.channel_id.clone(),
            nonce: nonce.to_vec(),
            ciphertext,
        })
    }
}

pub fn encode_nonce(counter: u64) -> [u8; NONCE_LEN] {
    let mut nonce = [0u8; NONCE_LEN];
    nonce[NONCE_COUNTER_OFFSET..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

pub fn decode_nonce(nonce: &[u8]) -> Result<u64, CryptoError> {
    let nonce: &[u8; NONCE_LEN] = nonce.try_into().map_err(|_| CryptoError::InvalidNonce)?;
    if nonce[..NONCE_COUNTER_OFFSET] != [0u8; NONCE_COUNTER_OFFSET] {
        return Err(CryptoError::InvalidNonce);
    }
    let counter: [u8; 8] = nonce[NONCE_COUNTER_OFFSET..]
        .try_into()
        .map_err(|_| CryptoError::InvalidNonce)?;
    Ok(u64::from_be_bytes(counter))
}

pub struct RequestAad<'a> {
    pub request_id: &'a str,
    pub host_id: &'a str,
    pub device_id: &'a str,
    pub kind: RequestKind,
    pub command_id: &'a str,
    pub expires_at_unix_ms: i64,
}

pub struct EventAad<'a> {
    pub host_id: &'a str,
    pub device_id: &'a str,
    pub channel_id: &'a str,
    pub created_at_unix_ms: i64,
}

pub fn request_kind_name(kind: RequestKind) -> &'static str {
    match kind {
        RequestKind::Unspecified => "REQUEST_KIND_UNSPECIFIED",
        RequestKind::Handshake => "REQUEST_KIND_HANDSHAKE",
        RequestKind::Query => "REQUEST_KIND_QUERY",
        RequestKind::Command => "REQUEST_KIND_COMMAND",
        RequestKind::PairingClaim => "REQUEST_KIND_PAIRING_CLAIM",
        RequestKind::PairingAuthorize => "REQUEST_KIND_PAIRING_AUTHORIZE",
        RequestKind::Revocation => "REQUEST_KIND_REVOCATION",
        RequestKind::HostClients => "REQUEST_KIND_HOST_CLIENTS",
        RequestKind::AccessReady => "REQUEST_KIND_ACCESS_READY",
        RequestKind::Authority => "REQUEST_KIND_AUTHORITY",
        RequestKind::SessionProof => "REQUEST_KIND_SESSION_PROOF",
        RequestKind::SelfStatus => "REQUEST_KIND_SELF_STATUS",
    }
}

pub fn request_aad(aad: &RequestAad<'_>) -> Vec<u8> {
    format!(
        "{REQUEST_AAD_DOMAIN}|{}|{}|{}|{}|{}|{}",
        aad.request_id,
        aad.host_id,
        aad.device_id,
        request_kind_name(aad.kind),
        aad.command_id,
        aad.expires_at_unix_ms
    )
    .into_bytes()
}

pub fn event_aad(aad: &EventAad<'_>) -> Vec<u8> {
    format!(
        "{EVENT_AAD_DOMAIN}|{}|{}|{}|{}",
        aad.host_id, aad.device_id, aad.channel_id, aad.created_at_unix_ms
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn initiator(prologue: &str) -> HandshakeState {
        let params: NoiseParams = NOISE_PROTOCOL.parse().unwrap();
        Builder::new(params)
            .local_private_key(&[7u8; 32])
            .prologue(prologue.as_bytes())
            .build_initiator()
            .unwrap()
    }

    #[test]
    fn host_responder_completes_and_keys_agree() {
        let host = HostIdentity::generate();
        let mut responder = host.begin("prologue").unwrap();
        let mut client = initiator("prologue");

        let mut msg = vec![0u8; 4096];
        let len = client.write_message(b"hello", &mut msg).unwrap();
        assert_eq!(responder.read(&msg[..len]).unwrap(), b"hello");
        let ready = responder.write(b"ready").unwrap();
        let len = client.read_message(&ready, &mut msg).unwrap();
        assert_eq!(&msg[..len], b"ready");
        let len = client.write_message(b"done", &mut msg).unwrap();
        assert_eq!(responder.read(&msg[..len]).unwrap(), b"done");
        let remote = responder.remote_static().unwrap();
        let keys = responder.finish().unwrap();
        assert_ne!(keys.c2h, keys.h2c);
        assert!(remote.iter().any(|byte| *byte != 0));
    }

    #[test]
    fn frames_reject_wrong_aad_and_replay() {
        let channel = SecureChannel::new("ch", ChannelKeys::new([1u8; 32], [1u8; 32]));
        let frame = channel.seal_response(b"aad", b"payload").unwrap();
        let reader = SecureChannel::new("ch", ChannelKeys::new([1u8; 32], [1u8; 32]));
        let direct = ChaCha20Poly1305::new_from_slice(&[1u8; 32])
            .unwrap()
            .decrypt(
                Nonce::from_slice(&frame.nonce),
                Payload {
                    msg: &frame.ciphertext,
                    aad: b"aad",
                },
            );
        assert_eq!(direct.as_deref(), Ok(&b"payload"[..]));
        assert_eq!(reader.open_request(&frame, b"aad").unwrap(), b"payload");
        let wrong_aad = SecureChannel::new("ch", ChannelKeys::new([1u8; 32], [1u8; 32]));
        assert!(matches!(
            wrong_aad.open_request(&frame, b"other"),
            Err(CryptoError::AuthenticationFailed)
        ));
        let replay = SecureChannel::new("ch", ChannelKeys::new([1u8; 32], [1u8; 32]));
        replay.open_request(&frame, b"aad").unwrap();
        assert!(matches!(
            replay.open_request(&frame, b"aad"),
            Err(CryptoError::Replay)
        ));
    }

    #[test]
    fn request_aad_binds_the_attempted_scope() {
        let aad = request_aad(&RequestAad {
            request_id: "r",
            host_id: "h",
            device_id: "d",
            kind: RequestKind::Query,
            command_id: "",
            expires_at_unix_ms: 5,
        });
        assert_eq!(
            aad,
            b"whalerein/v2/request|r|h|d|REQUEST_KIND_QUERY||5".to_vec()
        );
    }
}

#[cfg(test)]
mod more_tests {
    use super::*;

    #[test]
    fn prologues_bind_host_device_and_channel() {
        assert_eq!(
            pairing_prologue("h", "abc", "c"),
            "whalerein/v1/pairing|h|abc|c"
        );
        assert_eq!(
            channel_prologue("h", "d", "c"),
            "whalerein/v2/channel|h|d|c"
        );
        let aad = event_aad(&EventAad {
            host_id: "h",
            device_id: "d",
            channel_id: "c",
            created_at_unix_ms: 4,
        });
        assert_eq!(aad, b"whalerein/v2/event|h|d|c|4".to_vec());
    }

    #[test]
    fn invalid_nonce_and_channel_are_rejected() {
        assert!(matches!(
            decode_nonce(&[0u8; 8]),
            Err(CryptoError::InvalidNonce)
        ));
        let mut nonce = [0u8; 12];
        nonce[0] = 1;
        assert!(matches!(
            decode_nonce(&nonce),
            Err(CryptoError::InvalidNonce)
        ));
        let channel = SecureChannel::new("ch", ChannelKeys::new([1u8; 32], [1u8; 32]));
        let mut frame = channel.seal_response(b"a", b"p").unwrap();
        frame.channel_id = "other".into();
        assert!(matches!(
            channel.open_request(&frame, b"a"),
            Err(CryptoError::ChannelMismatch)
        ));
    }

    #[test]
    fn event_frames_have_their_own_counter() {
        let channel = SecureChannel::new("ch", ChannelKeys::new([1u8; 32], [1u8; 32]));
        let first = channel.seal_event(b"a", b"p").unwrap();
        let second = channel.seal_event(b"a", b"p").unwrap();
        assert_ne!(first.nonce, second.nonce);
        assert_eq!(channel.channel_id(), "ch");
    }

    #[test]
    fn identities_are_reproducible_from_private_bytes() {
        let key = [5u8; 32];
        let first = HostIdentity::from_private(key).unwrap();
        let second = HostIdentity::from_private(key).unwrap();
        assert_eq!(first.public_key(), second.public_key());
        assert_eq!(first.fingerprint().len(), 64);
        let generated = HostIdentity::generate();
        assert_ne!(generated.public_key(), first.public_key());
    }
}

#[cfg(test)]
mod misuse_tests {
    use super::*;

    #[test]
    fn a_finished_handshake_cannot_write_or_read_again() {
        let host = HostIdentity::generate();
        let mut responder = host.begin("p").unwrap();
        let mut client = {
            let params: NoiseParams = NOISE_PROTOCOL.parse().unwrap();
            Builder::new(params)
                .local_private_key(&[3u8; 32])
                .prologue(b"p")
                .build_initiator()
                .unwrap()
        };
        let mut message = vec![0u8; 4096];
        let len = client.write_message(b"", &mut message).unwrap();
        responder.read(&message[..len]).unwrap();
        let second = responder.write(b"").unwrap();
        let len = client.read_message(&second, &mut message).unwrap();
        assert_eq!(len, 0);
        let len = client.write_message(b"", &mut message).unwrap();
        responder.read(&message[..len]).unwrap();
        assert!(responder.finished());
        assert!(matches!(
            responder.write(b""),
            Err(CryptoError::HandshakeComplete)
        ));
        assert!(matches!(
            responder.read(b"x"),
            Err(CryptoError::HandshakeComplete)
        ));
        responder.finish().unwrap();
    }

    #[test]
    fn an_unfinished_handshake_has_no_keys() {
        let host = HostIdentity::generate();
        let responder = host.begin("p").unwrap();
        assert!(matches!(
            responder.finish(),
            Err(CryptoError::HandshakeIncomplete)
        ));
    }

    #[test]
    fn the_owner_can_export_the_persisted_private_key() {
        let identity = HostIdentity::from_private([4u8; 32]).unwrap();
        assert_eq!(identity.private_key(), &[4u8; 32]);
        assert_ne!(identity.public_key(), &[4u8; 32]);
        assert_eq!(identity.fingerprint(), identity.fingerprint());
    }

    #[test]
    fn authorization_signatures_verify_against_the_registered_key() {
        use ed25519_dalek::Verifier as _;
        let identity = HostIdentity::from_private([6u8; 32]).unwrap();
        let message = b"whalerein/v1/host-auth|invitation|host-1||1";
        let signature = identity.sign_authorization(message);
        let key =
            ed25519_dalek::VerifyingKey::from_bytes(&identity.authorization_public_key()).unwrap();
        let sig = ed25519_dalek::Signature::from_bytes(&signature);
        assert!(key.verify(message, &sig).is_ok());
        assert!(key.verify(b"other", &sig).is_err());
    }

    #[test]
    fn invalid_private_key_lengths_are_not_constructible_from_bytes() {
        // from_private takes a fixed array, so length is enforced by the type.
        assert!(HostIdentity::from_private([0u8; 32]).is_ok());
    }
}
