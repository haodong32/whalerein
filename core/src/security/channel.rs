//! Core routing metadata and shared v1 record protection.

use prost::Message;
use whalerein_crypto::{event_aad, request_aad, ChannelRole};
use whalerein_proto::EncryptedFrame;

use super::SecurityError;
#[cfg(feature = "protocol-testing")]
pub use whalerein_crypto::{decode_nonce, encode_nonce};
pub use whalerein_crypto::{ChannelKeys, EventAad, RequestAad};

#[derive(Clone)]
pub struct SecureChannel {
    inner: whalerein_crypto::SecureChannel,
    host_id: String,
    device_id: String,
    #[cfg(any(test, feature = "test-support", feature = "protocol-testing"))]
    opposite: std::sync::Arc<std::sync::OnceLock<whalerein_crypto::SecureChannel>>,
}

impl std::fmt::Debug for SecureChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureChannel")
            .field("channel_id", &self.channel_id())
            .finish_non_exhaustive()
    }
}

impl SecureChannel {
    pub fn from_keys(
        keys: ChannelKeys,
        channel_id: impl Into<String>,
        host_id: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Result<Self, SecurityError> {
        let channel_id = channel_id.into();
        if channel_id.is_empty() {
            return Err(SecurityError::InvalidKey);
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(channel) = fixture_channels()
            .lock()
            .expect("fixture channels")
            .remove(&channel_id)
        {
            return Ok(channel);
        }
        Ok(Self {
            inner: whalerein_crypto::SecureChannel::new(ChannelRole::Device, channel_id, keys),
            host_id: host_id.into(),
            device_id: device_id.into(),
            #[cfg(any(test, feature = "test-support", feature = "protocol-testing"))]
            opposite: Default::default(),
        })
    }

    #[cfg(any(test, feature = "test-support", feature = "protocol-testing"))]
    pub fn from_split(
        keys: ([u8; 32], [u8; 32]),
        channel_id: impl Into<String>,
        host_id: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Result<Self, SecurityError> {
        Self::from_keys(
            ChannelKeys::from_split(keys),
            channel_id,
            host_id,
            device_id,
        )
    }

    pub fn channel_id(&self) -> &str {
        self.inner.channel_id()
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn rotation_required(&self) -> bool {
        self.inner.rotation_required()
    }

    #[cfg(test)]
    pub fn reach_send_ceiling_for_test(&self) {
        self.inner.reach_send_ceiling_for_test();
    }

    #[cfg(test)]
    pub fn reach_age_ceiling_for_test(&self) {
        self.inner
            .set_age_for_test(whalerein_crypto::MAX_CHANNEL_AGE);
    }

    pub fn seal_request(
        &self,
        aad: &RequestAad<'_>,
        plaintext: &[u8],
    ) -> Result<EncryptedFrame, SecurityError> {
        Ok(self.inner.seal(&request_aad(aad), plaintext)?)
    }

    pub fn open_request(
        &self,
        aad: &RequestAad<'_>,
        frame: &EncryptedFrame,
    ) -> Result<Vec<u8>, SecurityError> {
        self.open(&request_aad(aad), frame)
    }

    pub fn open_event(
        &self,
        aad: &EventAad<'_>,
        frame: &EncryptedFrame,
    ) -> Result<Vec<u8>, SecurityError> {
        self.open(&event_aad(aad), frame)
    }

    fn open(&self, aad: &[u8], frame: &EncryptedFrame) -> Result<Vec<u8>, SecurityError> {
        if frame.channel_id != self.channel_id() {
            return Err(SecurityError::ChannelMismatch);
        }
        Ok(self.inner.open(aad, frame)?)
    }

    #[cfg(test)]
    pub fn seal_event(
        &self,
        aad: &EventAad<'_>,
        plaintext: &[u8],
    ) -> Result<EncryptedFrame, SecurityError> {
        Ok(self.peer_view().inner.seal(&event_aad(aad), plaintext)?)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_state_for_test(&self) {
        let mut channels = fixture_channels().lock().expect("fixture channels");
        if channels.len() >= 512 {
            channels.clear();
        }
        channels.insert(self.channel_id().to_owned(), self.clone());
    }

    #[cfg(any(test, feature = "test-support", feature = "protocol-testing"))]
    pub fn peer_view(&self) -> Self {
        Self {
            inner: self
                .opposite
                .get_or_init(|| self.inner.opposite_endpoint_for_test())
                .clone(),
            host_id: self.host_id.clone(),
            device_id: self.device_id.clone(),
            opposite: std::sync::Arc::new(std::sync::OnceLock::from(self.inner.clone())),
        }
    }

    #[cfg(feature = "protocol-testing")]
    pub fn key_fingerprint(&self) -> String {
        self.inner.key_fingerprint()
    }

    #[cfg(feature = "protocol-testing")]
    pub fn seal_raw(&self, aad: &[u8], plaintext: &[u8]) -> Result<EncryptedFrame, SecurityError> {
        Ok(self.inner.seal(aad, plaintext)?)
    }

    #[cfg(feature = "protocol-testing")]
    pub fn open_raw(&self, aad: &[u8], frame: &EncryptedFrame) -> Result<Vec<u8>, SecurityError> {
        self.open(aad, frame)
    }

    #[cfg(feature = "protocol-testing")]
    pub fn open_raw_parts(
        &self,
        aad: &[u8],
        nonce: &[u8],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, SecurityError> {
        self.open(
            aad,
            &EncryptedFrame {
                channel_id: self.channel_id().to_owned(),
                nonce: nonce.to_vec(),
                ciphertext: ciphertext.to_vec(),
            },
        )
    }
}

#[cfg(any(test, feature = "test-support"))]
fn fixture_channels() -> &'static std::sync::Mutex<std::collections::HashMap<String, SecureChannel>>
{
    static CHANNELS: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, SecureChannel>>,
    > = std::sync::LazyLock::new(Default::default);
    &CHANNELS
}

/// Escape one canonical approval field so the `|` separator cannot be forged
/// by content. The mapping is injective (`\` -> `\\`, `|` -> `\|`), matching
/// `host/runtime/src/security/digest.js`; values without those bytes keep
/// their historical digest.
fn escape_approval_field(value: &str) -> String {
    value.replace('\\', "\\\\").replace('|', "\\|")
}

/// Approval digest exactly as defined by the wire contract. The shared
/// vectors in `proto/v1/approval_digest_vectors.json` bind this
/// implementation to the Node connector.
///
/// `review_availability` is the canonical lowercase token
/// (`complete` / `incomplete` / `unavailable`). The bounded review facts are
/// part of the digest so a changed target or impact requires fresh review.
#[allow(clippy::too_many_arguments)]
pub fn approval_digest(
    approval_id: &str,
    session_id: &str,
    tool_name: &str,
    call_id: &str,
    reason: &str,
    review_action: &str,
    review_target: &str,
    review_impact: &str,
    review_availability: &str,
    version: i64,
    expires_at_unix_ms: i64,
) -> [u8; 32] {
    let canonical = format!(
        "whalerein/v2/approval|{}|{}|{}|{}|{}|{}|{}|{}|{}|{version}|{expires_at_unix_ms}",
        escape_approval_field(approval_id),
        escape_approval_field(session_id),
        escape_approval_field(tool_name),
        escape_approval_field(call_id),
        escape_approval_field(reason),
        escape_approval_field(review_action),
        escape_approval_field(review_target),
        escape_approval_field(review_impact),
        escape_approval_field(review_availability),
    );
    crate::util::sha256(canonical.as_bytes())
}

/// Seal arbitrary bytes with a raw application key.
///
/// Used by interop tooling and by Core's local draft store; both must bind the
/// ciphertext to caller-supplied associated data. These are not channel
/// records and therefore keep an independently random nonce.
pub fn seal_with_key(
    key: &[u8; 32],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), SecurityError> {
    let (nonce, ciphertext) = whalerein_crypto::seal_local(key, aad, plaintext)?;
    Ok((nonce.to_vec(), ciphertext))
}

/// Open arbitrary bytes with a raw application key.
///
/// Used by interop tooling and by Core's local draft store.
pub fn open_with_key(
    key: &[u8; 32],
    aad: &[u8],
    nonce: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, SecurityError> {
    Ok(whalerein_crypto::open_local(key, aad, nonce, ciphertext)?)
}

pub fn encode_frame(frame: &EncryptedFrame) -> Vec<u8> {
    frame.encode_to_vec()
}

pub fn decode_frame(bytes: &[u8]) -> Result<EncryptedFrame, SecurityError> {
    EncryptedFrame::decode(bytes).map_err(|_| SecurityError::InvalidMessage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_proto::RequestKind;

    fn channel() -> SecureChannel {
        SecureChannel::from_split(([7; 32], [8; 32]), "fixture-channel", "host-1", "device-1")
            .unwrap()
    }

    fn sample_request_aad() -> RequestAad<'static> {
        RequestAad {
            request_id: "request-1",
            host_id: "host-1",
            device_id: "device-1",
            kind: RequestKind::Query,
            command_id: "",
            expires_at_unix_ms: 50,
        }
    }

    #[test]
    fn approval_digest_matches_vector() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../proto/v1/approval_digest_vectors.json"
        ))
        .expect("shared approval digest vectors");
        let cases = vectors["cases"].as_array().expect("cases");
        let mut digest_of = std::collections::HashMap::new();
        for case in cases {
            let fields = &case["fields"];
            let digest = approval_digest(
                fields["approval_id"].as_str().unwrap(),
                fields["session_id"].as_str().unwrap(),
                fields["tool_name"].as_str().unwrap(),
                fields["call_id"].as_str().unwrap(),
                fields["reason"].as_str().unwrap(),
                fields["review_action"].as_str().unwrap(),
                fields["review_target"].as_str().unwrap(),
                fields["review_impact"].as_str().unwrap(),
                fields["review_availability"].as_str().unwrap(),
                fields["version"].as_i64().unwrap(),
                fields["expires_at_unix_ms"].as_i64().unwrap(),
            );
            let name = case["name"].as_str().unwrap();
            assert_eq!(
                hex::encode(digest),
                case["digest_hex"].as_str().unwrap(),
                "shared vector {name}"
            );
            digest_of.insert(name.to_owned(), digest);
        }
        for pair in vectors
            .get("must_differ")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
        {
            let left = pair[0].as_str().unwrap();
            let right = pair[1].as_str().unwrap();
            assert_ne!(digest_of[left], digest_of[right], "{left} vs {right}");
        }
    }

    #[test]
    fn routed_approval_digest_matches_public_vectors() {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../proto/v1/approval_digest_v2_vectors.json"
        ))
        .expect("routed approval digest vectors");
        let cases = vectors["cases"].as_array().expect("cases");
        let mut digest_of = std::collections::HashMap::new();
        for case in cases {
            let fields = &case["fields"];
            let digest = approval_digest(
                fields["approval_id"].as_str().unwrap(),
                fields["session_id"].as_str().unwrap(),
                fields["tool_name"].as_str().unwrap(),
                fields["call_id"].as_str().unwrap(),
                fields["reason"].as_str().unwrap(),
                fields["review_action"].as_str().unwrap_or(""),
                fields["review_target"].as_str().unwrap_or(""),
                fields["review_impact"].as_str().unwrap_or(""),
                fields["review_availability"]
                    .as_str()
                    .unwrap_or("unavailable"),
                fields["version"].as_i64().unwrap(),
                fields["expires_at_unix_ms"].as_i64().unwrap(),
            );
            let name = case["name"].as_str().unwrap();
            assert_eq!(
                hex::encode(digest),
                case["digest_hex"].as_str().unwrap(),
                "routed vector {name}"
            );
            digest_of.insert(name.to_owned(), digest);
        }
        for pair in vectors
            .get("must_differ")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
        {
            let left = pair[0].as_str().unwrap();
            let right = pair[1].as_str().unwrap();
            assert_ne!(digest_of[left], digest_of[right], "{left} vs {right}");
        }
        // A changed review fact must change the canonical value.
        assert_ne!(
            approval_digest(
                "appr", "sess", "Write", "call", "reason", "a", "b", "c", "complete", 3, 1
            ),
            approval_digest(
                "appr", "sess", "Write", "call", "reason", "a", "b2", "c", "complete", 3, 1
            )
        );
    }

    #[test]
    fn seals_and_opens_with_raw_key_and_rejects_wrong_aad() {
        let key = [3u8; 32];
        let (nonce, ciphertext) = seal_with_key(&key, b"aad", b"data").unwrap();
        assert_eq!(
            open_with_key(&key, b"aad", &nonce, &ciphertext).unwrap(),
            b"data"
        );
        assert!(open_with_key(&key, b"other", &nonce, &ciphertext).is_err());
        assert!(matches!(
            open_with_key(&key, b"aad", &nonce[..11], &ciphertext),
            Err(SecurityError::InvalidNonce)
        ));
    }

    #[test]
    fn decodes_encoded_frame_and_rejects_malformed_bytes() {
        let frame = channel()
            .seal_request(&sample_request_aad(), b"payload")
            .unwrap();
        assert_eq!(decode_frame(&encode_frame(&frame)).unwrap(), frame);
        assert!(matches!(
            decode_frame(b"not a frame"),
            Err(SecurityError::InvalidMessage)
        ));
    }
}
