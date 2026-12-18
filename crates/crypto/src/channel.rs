use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit};
use whalerein_proto::{EncryptedFrame, RequestKind};
use zeroize::ZeroizeOnDrop;

use crate::{ChannelKeys, CryptoError};

pub const REQUEST_AAD_DOMAIN: &str = "whalerein/v1/request";
pub const EVENT_AAD_DOMAIN: &str = "whalerein/v1/event";
pub const NONCE_LEN: usize = 12;
pub const NONCE_COUNTER_OFFSET: usize = 4;
/// Authenticated receive window per direction, in records (WIRE.md v1).
pub const REPLAY_WINDOW: u64 = 128;
const WINDOW_WORDS: usize = (REPLAY_WINDOW / 64) as usize;
pub const MAX_CHANNEL_AGE: Duration = Duration::from_secs(24 * 60 * 60);
pub const MAX_DIRECTION_FRAMES: u64 = 1 << 20;

/// Authenticated receive window for one direction ([`REPLAY_WINDOW`] frames).
struct ReceiveWindow {
    highest: Option<u64>,
    /// Bit 0 of `seen[0]` is `highest`; bit N is `highest - N`.
    seen: [u64; WINDOW_WORDS],
}

impl Default for ReceiveWindow {
    fn default() -> Self {
        Self {
            highest: None,
            seen: [0; WINDOW_WORDS],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowVerdict {
    Accept,
    Replay,
    Stale,
}

impl ReceiveWindow {
    fn classify(&self, counter: u64) -> WindowVerdict {
        let Some(highest) = self.highest else {
            return WindowVerdict::Accept;
        };
        if counter > highest {
            return WindowVerdict::Accept;
        }
        let delta = highest - counter;
        if delta >= REPLAY_WINDOW {
            return WindowVerdict::Stale;
        }
        let word = (delta / 64) as usize;
        let bit = (delta % 64) as u32;
        if self.seen[word] & (1u64 << bit) != 0 {
            WindowVerdict::Replay
        } else {
            WindowVerdict::Accept
        }
    }

    /// Commit an authenticated record. Only call after successful decryption.
    fn record(&mut self, counter: u64) {
        match self.highest {
            None => {
                self.highest = Some(counter);
                self.seen = [0; WINDOW_WORDS];
                self.seen[0] = 1;
            }
            Some(highest) if counter > highest => {
                let shift = counter - highest;
                if shift >= REPLAY_WINDOW {
                    self.seen = [0; WINDOW_WORDS];
                    self.seen[0] = 1;
                } else {
                    let word_shift = (shift / 64) as usize;
                    let bit_shift = (shift % 64) as u32;
                    for i in (0..WINDOW_WORDS).rev() {
                        if i < word_shift {
                            self.seen[i] = 0;
                        } else {
                            let mut val = self.seen[i - word_shift] << bit_shift;
                            if bit_shift > 0 && i > word_shift {
                                val |= self.seen[i - word_shift - 1] >> (64 - bit_shift);
                            }
                            self.seen[i] = val;
                        }
                    }
                    self.seen[0] |= 1;
                }
                self.highest = Some(counter);
            }
            Some(highest) => {
                let delta = highest - counter;
                if delta < REPLAY_WINDOW {
                    let word = (delta / 64) as usize;
                    let bit = (delta % 64) as u32;
                    self.seen[word] |= 1u64 << bit;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelRole {
    Device,
    Host,
}

#[derive(ZeroizeOnDrop)]
struct ChannelState {
    keys: ChannelKeys,
    #[zeroize(skip)]
    opened: Instant,
    #[zeroize(skip)]
    opened_wall: SystemTime,
    #[cfg(feature = "protocol-testing")]
    #[zeroize(skip)]
    age_for_test: std::sync::OnceLock<Duration>,
    #[zeroize(skip)]
    send: AtomicU64,
    #[zeroize(skip)]
    receive: Mutex<ReceiveWindow>,
}

/// Cloned handles share the counter and replay window for their endpoint.
#[derive(Clone)]
pub struct SecureChannel {
    role: ChannelRole,
    channel_id: String,
    state: Arc<ChannelState>,
}

impl ZeroizeOnDrop for SecureChannel {}

impl std::fmt::Debug for SecureChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureChannel")
            .field("channel_id", &self.channel_id)
            .field("role", &self.role)
            .finish_non_exhaustive()
    }
}

impl SecureChannel {
    pub fn new(role: ChannelRole, channel_id: String, keys: ChannelKeys) -> Self {
        Self {
            role,
            channel_id,
            state: Arc::new(ChannelState {
                keys,
                opened: Instant::now(),
                opened_wall: SystemTime::now(),
                #[cfg(feature = "protocol-testing")]
                age_for_test: std::sync::OnceLock::new(),
                send: AtomicU64::new(0),
                receive: Mutex::new(ReceiveWindow::default()),
            }),
        }
    }

    pub fn channel_id(&self) -> &str {
        &self.channel_id
    }

    #[cfg(feature = "protocol-testing")]
    pub fn reach_send_ceiling_for_test(&self) {
        self.state
            .send
            .store(MAX_DIRECTION_FRAMES, Ordering::Relaxed);
    }

    #[cfg(feature = "protocol-testing")]
    pub fn set_age_for_test(&self, age: Duration) {
        self.state
            .age_for_test
            .set(age)
            .expect("test clock initialized once");
    }

    #[cfg(feature = "protocol-testing")]
    pub fn opposite_endpoint_for_test(&self) -> Self {
        let role = match self.role {
            ChannelRole::Device => ChannelRole::Host,
            ChannelRole::Host => ChannelRole::Device,
        };
        Self::new(
            role,
            self.channel_id.clone(),
            ChannelKeys::from_split(self.state.keys.split_for_test()),
        )
    }

    #[cfg(feature = "protocol-testing")]
    pub fn key_fingerprint(&self) -> String {
        use sha2::{Digest as _, Sha256};
        let mut digest = Sha256::new();
        digest.update(&self.state.keys.c2h[..]);
        digest.update(&self.state.keys.h2c[..]);
        hex::encode(digest.finalize())
    }

    fn expired(&self) -> bool {
        #[cfg(feature = "protocol-testing")]
        if let Some(age) = self.state.age_for_test.get() {
            return *age >= MAX_CHANNEL_AGE;
        }
        self.state.opened.elapsed() >= MAX_CHANNEL_AGE
            || self
                .state
                .opened_wall
                .elapsed()
                .is_ok_and(|age| age >= MAX_CHANNEL_AGE)
    }

    pub fn rotation_required(&self) -> bool {
        self.expired()
            || self.state.send.load(Ordering::Relaxed) >= MAX_DIRECTION_FRAMES
            || self.state.receive.lock().map_or(true, |window| {
                window
                    .highest
                    .is_some_and(|highest| highest >= MAX_DIRECTION_FRAMES - 1)
            })
    }

    pub fn seal(&self, aad: &[u8], plaintext: &[u8]) -> Result<EncryptedFrame, CryptoError> {
        let send = &self.state.send;
        let mut counter = send.load(Ordering::Relaxed);
        loop {
            if counter == u64::MAX {
                return Err(CryptoError::NonceExhausted);
            }
            if counter >= MAX_DIRECTION_FRAMES || self.rotation_required() {
                return Err(CryptoError::RotationRequired);
            }
            match send.compare_exchange_weak(
                counter,
                counter + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => counter = observed,
            }
        }

        let nonce = encode_nonce(counter);
        let key = match self.role {
            ChannelRole::Device => &self.state.keys.c2h,
            ChannelRole::Host => &self.state.keys.h2c,
        };
        let ciphertext = ChaCha20Poly1305::new(key.into())
            .encrypt(
                &nonce.into(),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::Authentication)?;
        Ok(EncryptedFrame {
            channel_id: self.channel_id.clone(),
            nonce: nonce.to_vec(),
            ciphertext,
        })
    }

    pub fn open(&self, aad: &[u8], frame: &EncryptedFrame) -> Result<Vec<u8>, CryptoError> {
        if frame.channel_id != self.channel_id {
            return Err(CryptoError::Authentication);
        }
        let counter = decode_nonce(&frame.nonce)?;
        if counter == u64::MAX {
            return Err(CryptoError::NonceExhausted);
        }
        if self.expired() {
            return Err(CryptoError::RotationRequired);
        }
        let mut window = self
            .state
            .receive
            .lock()
            .map_err(|_| CryptoError::Authentication)?;
        match window.classify(counter) {
            WindowVerdict::Accept => {}
            WindowVerdict::Replay => return Err(CryptoError::Replay),
            WindowVerdict::Stale => return Err(CryptoError::Stale),
        }

        let key = match self.role {
            ChannelRole::Device => &self.state.keys.h2c,
            ChannelRole::Host => &self.state.keys.c2h,
        };
        let nonce: [u8; NONCE_LEN] = encode_nonce(counter);
        let plaintext = ChaCha20Poly1305::new(key.into())
            .decrypt(
                &nonce.into(),
                Payload {
                    msg: &frame.ciphertext,
                    aad,
                },
            )
            .map_err(|_| CryptoError::Authentication)?;
        if counter >= MAX_DIRECTION_FRAMES {
            return Err(CryptoError::RotationRequired);
        }
        window.record(counter);
        Ok(plaintext)
    }
}

pub fn encode_nonce(counter: u64) -> [u8; NONCE_LEN] {
    let mut nonce = [0; NONCE_LEN];
    nonce[NONCE_COUNTER_OFFSET..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

pub fn decode_nonce(nonce: &[u8]) -> Result<u64, CryptoError> {
    let nonce: &[u8; NONCE_LEN] = nonce.try_into().map_err(|_| CryptoError::InvalidNonce)?;
    if nonce[..NONCE_COUNTER_OFFSET] != [0; NONCE_COUNTER_OFFSET] {
        return Err(CryptoError::InvalidNonce);
    }
    let counter = nonce[NONCE_COUNTER_OFFSET..]
        .try_into()
        .expect("fixed counter length");
    Ok(u64::from_be_bytes(counter))
}

/// Request metadata bound into an encrypted request frame.
#[derive(Debug, Clone)]
pub struct RequestAad<'a> {
    pub request_id: &'a str,
    pub host_id: &'a str,
    pub device_id: &'a str,
    pub kind: RequestKind,
    pub command_id: &'a str,
    pub expires_at_unix_ms: i64,
}

/// Event metadata bound into an encrypted event frame.
#[derive(Debug, Clone)]
pub struct EventAad<'a> {
    pub host_id: &'a str,
    pub device_id: &'a str,
    pub channel_id: &'a str,
    pub created_at_unix_ms: i64,
}

pub fn request_aad(aad: &RequestAad<'_>) -> Vec<u8> {
    format!(
        "{REQUEST_AAD_DOMAIN}|{}|{}|{}|{}|{}|{}",
        aad.request_id,
        aad.host_id,
        aad.device_id,
        aad.kind.as_str_name(),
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

    /// WIRE.md: "The receiver keeps an authenticated 128-record window per
    /// direction." Use the documented literal so a constant change cannot
    /// silently redefine the expected boundary.
    const DOCUMENTED_REPLAY_WINDOW: u64 = 128;

    fn channel(role: ChannelRole) -> SecureChannel {
        let keys = ChannelKeys {
            c2h: [21; 32],
            h2c: [24; 32],
        };
        SecureChannel::new(role, "fixture-channel".into(), keys)
    }

    #[test]
    fn replay_window_advances_only_after_authentication() {
        let sender = channel(ChannelRole::Device);
        let receiver = channel(ChannelRole::Host);
        let first = sender.seal(b"aad", b"AC-09").unwrap();
        assert_eq!(first.nonce, encode_nonce(0));
        sender
            .state
            .send
            .store(DOCUMENTED_REPLAY_WINDOW - 1, Ordering::Relaxed);
        let newest = sender.seal(b"aad", b"AC-09").unwrap();
        assert_eq!(
            receiver.open(b"wrong-aad", &newest),
            Err(CryptoError::Authentication)
        );
        assert_eq!(receiver.open(b"aad", &newest).unwrap(), b"AC-09");
        assert_eq!(receiver.open(b"aad", &first).unwrap(), b"AC-09");
        assert_eq!(receiver.open(b"aad", &first), Err(CryptoError::Replay));
        sender
            .state
            .send
            .store(DOCUMENTED_REPLAY_WINDOW * 2, Ordering::Relaxed);
        let newest = sender.seal(b"aad", b"AC-09").unwrap();
        assert_eq!(receiver.open(b"aad", &newest).unwrap(), b"AC-09");
        assert_eq!(receiver.open(b"aad", &first), Err(CryptoError::Stale));
        assert_eq!(REPLAY_WINDOW, DOCUMENTED_REPLAY_WINDOW);

        let mut invalid = newest.clone();
        invalid.channel_id = "different".into();
        assert_eq!(
            receiver.open(b"aad", &invalid),
            Err(CryptoError::Authentication)
        );
        invalid.channel_id = newest.channel_id;
        invalid.nonce[0] = 1;
        assert_eq!(
            receiver.open(b"aad", &invalid),
            Err(CryptoError::InvalidNonce)
        );
        assert_eq!(decode_nonce(&[0; 11]), Err(CryptoError::InvalidNonce));
    }

    #[test]
    fn rejects_record_outside_the_documented_128_record_window() {
        let sender = channel(ChannelRole::Device);
        let receiver = channel(ChannelRole::Host);
        let frames: Vec<_> = (0..=DOCUMENTED_REPLAY_WINDOW)
            .map(|_| sender.seal(b"aad", b"AC-09").unwrap())
            .collect();
        assert_eq!(decode_nonce(&frames[0].nonce).unwrap(), 0);
        assert_eq!(
            decode_nonce(&frames[DOCUMENTED_REPLAY_WINDOW as usize].nonce).unwrap(),
            DOCUMENTED_REPLAY_WINDOW
        );
        // Accept 2..=128, leaving counters 0 and 1 undelivered.
        for frame in &frames[2..=DOCUMENTED_REPLAY_WINDOW as usize] {
            assert_eq!(receiver.open(b"aad", frame).unwrap(), b"AC-09");
        }
        // Counter 0 is 128 behind the highest accepted counter (128): outside
        // the documented window, so it must be stale rather than accepted.
        assert_eq!(receiver.open(b"aad", &frames[0]), Err(CryptoError::Stale));
        // Counter 1 is 127 behind: still inside the window and accepted.
        assert_eq!(receiver.open(b"aad", &frames[1]).unwrap(), b"AC-09");
    }

    #[test]
    fn shared_send_counter_stays_unique_and_never_wraps() {
        for role in [ChannelRole::Device, ChannelRole::Host] {
            let channel = channel(role);
            let results = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        let channel = channel.clone();
                        scope.spawn(move || {
                            decode_nonce(&channel.seal(b"", b"AC-09").unwrap().nonce).unwrap()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap())
                    .collect::<std::collections::BTreeSet<_>>()
            });
            assert_eq!(
                results.into_iter().collect::<Vec<_>>(),
                (0..8).collect::<Vec<_>>()
            );
            channel.state.send.store(u64::MAX, Ordering::Relaxed);
            for _ in 0..2 {
                assert_eq!(
                    channel.seal(b"", b"AC-09"),
                    Err(CryptoError::NonceExhausted)
                );
            }
            assert_eq!(channel.state.send.load(Ordering::Relaxed), u64::MAX);
            let invalid = EncryptedFrame {
                channel_id: channel.channel_id().into(),
                nonce: encode_nonce(u64::MAX).to_vec(),
                ciphertext: vec![],
            };
            assert_eq!(
                channel.open(b"", &invalid),
                Err(CryptoError::NonceExhausted)
            );
        }
    }

    #[test]
    fn frame_and_age_boundaries_require_rotation() {
        let mut sender = channel(ChannelRole::Device);
        let receiver = channel(ChannelRole::Host);
        sender
            .state
            .send
            .store(MAX_DIRECTION_FRAMES - 1, Ordering::Relaxed);
        assert!(!sender.rotation_required());
        let last = sender.seal(b"", b"AC-11").unwrap();
        assert!(sender.rotation_required());
        assert_eq!(
            sender.seal(b"", b"AC-11"),
            Err(CryptoError::RotationRequired)
        );
        assert!(!receiver.rotation_required());
        assert_eq!(receiver.open(b"", &last).unwrap(), b"AC-11");
        assert!(receiver.rotation_required());
        assert_eq!(
            receiver.seal(b"", b"AC-11"),
            Err(CryptoError::RotationRequired)
        );

        let mut forged = last.clone();
        forged.nonce = encode_nonce(MAX_DIRECTION_FRAMES).to_vec();
        assert_eq!(
            receiver.open(b"", &forged),
            Err(CryptoError::Authentication)
        );

        Arc::get_mut(&mut sender.state).unwrap().opened = Instant::now() - MAX_CHANNEL_AGE;
        sender.state.send.store(0, Ordering::Relaxed);
        assert!(sender.rotation_required());
        assert_eq!(
            sender.seal(b"", b"AC-11"),
            Err(CryptoError::RotationRequired)
        );
        assert_eq!(sender.open(b"", &last), Err(CryptoError::RotationRequired));
    }

    #[test]
    fn event_metadata_is_bound_to_the_v3_domain() {
        let aad = event_aad(&EventAad {
            host_id: "h",
            device_id: "d",
            channel_id: "c",
            created_at_unix_ms: 10,
        });
        assert_eq!(aad, b"whalerein/v1/event|h|d|c|10");
    }
}
