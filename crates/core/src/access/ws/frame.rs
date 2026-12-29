//! Binary WebSocket frame codec.
//!
//! One canonical protobuf `whalerein.v1.WsFrame` with the frame-type and flag
//! vocabulary shared with the Access listener. Encoding and decoding validate
//! the size bound and the flag set; the frame-specific constants live here.

use crate::access::AccessError;

/// Hard bound on one encoded frame, matching the Access listener bound.
pub const MAX_FRAME_BYTES: usize = 1 << 20;

/// A delivery that must be acknowledged.
pub const FLAG_RELIABLE: u16 = 1;

#[cfg(any(test, feature = "test-support"))]
pub const FLAG_BEST_EFFORT: u16 = 0;

/// Frame types carried by `whalerein.v1.WsFrame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Subscribe = 1,
    Unsubscribe = 2,
    Publish = 3,
    Deliver = 4,
    Ack = 5,
    Reauth = 8,
}

impl FrameType {
    fn from_wire(value: i32) -> Option<Self> {
        Some(match value {
            1 => Self::Subscribe,
            2 => Self::Unsubscribe,
            3 => Self::Publish,
            4 => Self::Deliver,
            5 => Self::Ack,
            8 => Self::Reauth,
            _ => return None,
        })
    }
}

/// One binary transport frame backed by `whalerein.v1.WsFrame`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub kind: Option<FrameType>,
    pub flags: u16,
    pub message_id: u64,
    pub deadline_unix_ms: u64,
    pub error_code: u32,
    /// Optional shared `ErrorCode` that explains a retryable status; zero
    /// means none.
    pub reason: u32,
    /// Optional server backoff hint in milliseconds; zero means unknown.
    pub retry_after_ms: u32,
    pub channel: String,
    pub correlation: Vec<u8>,
    pub body: Vec<u8>,
}

impl Frame {
    /// Encode one canonical protobuf `whalerein.v1.WsFrame`.
    pub fn encode(&self) -> Result<Vec<u8>, AccessError> {
        let kind =
            self.kind
                .ok_or_else(|| AccessError::protocol("frame type is missing"))? as i32;
        if self.flags & !FLAG_RELIABLE != 0 {
            return Err(AccessError::protocol("unknown frame flags"));
        }
        if self.channel.len() > u16::MAX as usize
            || self.correlation.len() > u16::MAX as usize
            || self.body.len() > MAX_FRAME_BYTES
        {
            return Err(AccessError::protocol("frame exceeds the size bound"));
        }
        let wire = whalerein_proto::WsFrame {
            r#type: kind,
            flags: u32::from(self.flags),
            message_id: self.message_id,
            deadline_unix_ms: i64::try_from(self.deadline_unix_ms).unwrap_or(i64::MAX),
            error_code: self.error_code,
            reason: i32::try_from(self.reason).unwrap_or(0),
            retry_after_ms: self.retry_after_ms,
            channel: self.channel.clone(),
            correlation: self.correlation.clone(),
            body: self.body.clone(),
        };
        let encoded = prost::Message::encode_to_vec(&wire);
        if encoded.len() > MAX_FRAME_BYTES {
            return Err(AccessError::protocol("frame exceeds the size bound"));
        }
        Ok(encoded)
    }

    /// Decode one canonical protobuf `whalerein.v1.WsFrame`.
    pub fn decode(bytes: &[u8]) -> Result<Self, AccessError> {
        if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES {
            return Err(AccessError::protocol("frame exceeds the size bound"));
        }
        let wire: whalerein_proto::WsFrame = prost::Message::decode(bytes)
            .map_err(|_| AccessError::protocol("malformed WebSocket frame"))?;
        let kind = FrameType::from_wire(wire.r#type)
            .ok_or_else(|| AccessError::protocol("unknown frame type"))?;
        if wire.flags & !u32::from(FLAG_RELIABLE) != 0 {
            return Err(AccessError::protocol("unknown frame flags"));
        }
        Ok(Self {
            kind: Some(kind),
            flags: wire.flags as u16,
            message_id: wire.message_id,
            // A negative wire deadline is invalid; 0 means "no deadline" and
            // must never turn into a near-infinite u64 through a cast.
            deadline_unix_ms: u64::try_from(wire.deadline_unix_ms).unwrap_or(0),
            error_code: wire.error_code,
            reason: u32::try_from(wire.reason).unwrap_or(0),
            retry_after_ms: wire.retry_after_ms,
            channel: wire.channel,
            correlation: wire.correlation,
            body: wire.body,
        })
    }
}

/// One bare acknowledgement for a received delivery.
pub(super) fn ack_for(message_id: u64) -> Frame {
    Frame {
        kind: Some(FrameType::Ack),
        message_id,
        ..Frame::default()
    }
}

/// Best-effort acknowledgement facts for a frame whose type or flags this build
/// does not accept. The canonical protobuf still decodes, so the reliable flag
/// and message identity are trustworthy even when the frame type is unknown; a
/// frame that does not decode at all carries no identity to acknowledge.
pub(super) fn ack_target_for_undecodable(bytes: &[u8]) -> Option<(u64, bool)> {
    let wire = <whalerein_proto::WsFrame as prost::Message>::decode(bytes).ok()?;
    Some((wire.message_id, wire.flags & u32::from(FLAG_RELIABLE) != 0))
}
