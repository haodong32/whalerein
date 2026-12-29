//! WebSocket device connection.
//!
//! The device subscribes to its own control event, notice and reply channels
//! reliably and to its live preview channel best-effort, and publishes its
//! receive advertisement after every successful connection. Connection state
//! lives in `runtime` memory; this module never writes it to disk. A revoked
//! device stops reconnecting when the caller's stop predicate becomes true.

use std::time::Duration;

mod connection;
mod frame;
mod lanes;
#[cfg(test)]
mod tests;

/// Upper bound for one socket write or queue handoff. A peer that stops
/// reading must fail the connection instead of freezing reads, pings and RPCs.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[allow(unused_imports)]
pub use connection::{
    backoff_delay, DeliveryClass, DeviceWsClient, PermitRefresh, PermitRefreshFn,
    PermitRefreshFuture, WsConnectionEvent, WsSettings, BACKOFF_BASE, BACKOFF_CAP, CONNECT_TIMEOUT,
    DEFAULT_PING_INTERVAL, DEFAULT_REAUTH_INTERVAL, STABLE_CONNECTION, STABLE_HEALTHY_MIN,
    WS_SUBPROTOCOL,
};
#[cfg(any(test, feature = "test-support"))]
pub use frame::FLAG_BEST_EFFORT;
#[allow(unused_imports)]
pub use frame::{Frame, FrameType, FLAG_RELIABLE, MAX_FRAME_BYTES};
#[allow(unused_imports)]
pub use lanes::{
    device_command_channel, device_event_channel, device_heartbeat_ack_channel,
    device_heartbeat_channel, device_live_channel, device_notice_channel, device_query_channel,
    device_read_channel, device_receipt_channel, device_reply_channel, device_state_channel,
    presence_channel, PublisherSlot, QueryPublisher, QueryReply, Recycle, RequestLaneClient,
    RequestLaneSlot,
};
