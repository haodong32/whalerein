//! Internal Access transports: HTTPS and WebSocket.

pub mod http;
pub(crate) mod tls;
pub(crate) mod transport;
pub mod ws;

pub use http::{
    AccessClient, AccessError, AccessErrorKind, HostDirectoryPreview, RelayObjectStreamError,
};
pub use ws::{
    backoff_delay, DeliveryClass, DeviceWsClient, PublisherSlot, QueryReply, WsConnectionEvent,
    WsSettings,
};

#[cfg(test)]
pub use ws::BACKOFF_CAP;
#[cfg(any(test, feature = "test-support"))]
pub use ws::{
    device_event_channel, device_live_channel, device_notice_channel, device_reply_channel,
};
