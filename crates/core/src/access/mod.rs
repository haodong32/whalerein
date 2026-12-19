//! Internal Access transports: HTTPS and WebSocket.

pub mod http;
pub(crate) mod tls;
pub(crate) mod transport;
pub mod ws;

pub use http::{
    AccessClient, AccessError, AccessErrorKind, HostDirectoryPreview, RelayObjectStreamError,
};
pub use ws::{
    backoff_delay, DeliveryClass, DeviceWsClient, PublisherSlot, QueryReply, Recycle,
    RequestLaneClient, RequestLaneSlot, WsConnectionEvent, WsSettings,
};

#[cfg(test)]
pub use ws::BACKOFF_CAP;
#[cfg(any(test, feature = "test-support"))]
#[allow(unused_imports)]
pub use ws::{
    device_command_channel, device_event_channel, device_heartbeat_ack_channel,
    device_heartbeat_channel, device_live_channel, device_notice_channel, device_read_channel,
    device_receipt_channel, device_reply_channel, device_state_channel,
};
