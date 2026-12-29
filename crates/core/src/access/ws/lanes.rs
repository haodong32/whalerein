//! Durable lane and registration state for the Device WebSocket connection.
//!
//! Query publishing, the request-lane waiters, the publish/request handles the
//! connection run loop fills, and the channel-name helpers. The connection
//! itself lives in [`super::connection`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use prost::Message;
use tokio::sync::{mpsc, oneshot};
use whalerein_proto::{HostRequest, HostResult, RequestReceipt, RequestState};

use super::connection::DeviceWsClient;
use super::frame::{Frame, FrameType, FLAG_RELIABLE};
use super::WRITE_TIMEOUT;
use crate::access::http::QUOTA_EXHAUSTED_REASON;
use crate::access::AccessError;

/// Access reply status meaning "try again": every other non-zero status is a
/// terminal outcome for the addressed request.
pub(super) const REPLY_RETRYABLE: u32 = 503;

/// `ErrorCode.quota_exhausted`: the only reason that changes how a retryable
/// status is handled.
pub(super) const QUOTA_REASON_CODE: u32 = whalerein_proto::ErrorCode::QuotaExhausted as u32;

/// One reply received on the device reply channel. Transport identity stays
/// attached so the waiter registry can validate both before a payload is
/// accepted.
#[derive(Debug, Clone)]
pub struct QueryReply {
    pub result: HostResult,
    pub connection_generation: u64,
}

/// Mutable slot the long-lived connection fills with its publish handle.
#[derive(Default)]
pub struct PublisherSlot {
    inner: std::sync::Mutex<Option<Arc<QueryPublisher>>>,
}

impl PublisherSlot {
    pub(super) fn set(&self, publisher: Arc<QueryPublisher>) {
        *self.inner.lock().expect("ws publisher slot") = Some(publisher);
    }

    pub(crate) fn get(&self) -> Option<Arc<QueryPublisher>> {
        self.inner.lock().expect("ws publisher slot").clone()
    }

    pub(crate) fn clear(&self) {
        *self.inner.lock().expect("ws publisher slot") = None;
    }
}

/// A cloneable handle to the durable request lane of one device connection.
///
/// The connection's run loop owns the `DeviceWsClient`; callers hold this
/// handle and issue submit/read/heartbeat RPCs against the same connection,
/// generation and reply subscriptions. When the connection is not running the
/// slot is empty, so a caller can fall back to its provisioning path.
#[derive(Clone)]
pub struct RequestLaneClient {
    client: Arc<DeviceWsClient>,
    fault_reporter: Option<RequestLaneFaultReporter>,
}

/// Reports that one request-lane RPC failed on the generation it was issued
/// against, so the connection owner can retire that generation.
pub(crate) type RequestLaneFaultReporter = Arc<dyn Fn(u64, &'static str) + Send + Sync>;

/// One generation-scoped request to retire a WebSocket session. The target
/// generation is monotonic, so a late signal from an older session can never
/// close a newer one.
#[derive(Debug, Clone, Copy, Default)]
pub struct Recycle {
    pub generation: u64,
    pub reason: &'static str,
}

impl RequestLaneClient {
    pub(crate) fn with_fault_reporter(
        client: Arc<DeviceWsClient>,
        fault_reporter: RequestLaneFaultReporter,
    ) -> Self {
        Self {
            client,
            fault_reporter: Some(fault_reporter),
        }
    }

    pub(super) fn report_failure<T>(
        &self,
        generation: Option<u64>,
        result: &Result<T, AccessError>,
    ) {
        let (Some(generation), Some(reporter), Err(error)) =
            (generation, &self.fault_reporter, result)
        else {
            return;
        };
        if !error.is_retryable_transport() {
            return;
        }
        let reason = match error.kind {
            crate::access::AccessErrorKind::WaitTimeout => "reply_timeout",
            _ => "transport_error",
        };
        reporter(generation, reason);
    }

    /// True while this connection holds a live request-lane handle. The lane is
    /// cleared for the whole reconnect window, so callers can wait for the next
    /// subscribed generation instead of issuing a call that is guaranteed to
    /// fail.
    pub fn is_ready(&self) -> bool {
        self.client.request_slot.get().is_some()
    }

    /// Fail in-flight lane calls and make this generation's lane unavailable
    /// until the WebSocket loop publishes the next generation's handle.
    pub(crate) fn invalidate_generation(&self) {
        self.client.request_slot.clear();
        self.client
            .requests
            .fail_all(&|| AccessError::transport("the WebSocket request lane was recycled"));
    }

    pub async fn submit(&self, request: &HostRequest) -> Result<RequestReceipt, AccessError> {
        let generation = self.client.request_generation();
        let result = self.client.submit_request_ws(request).await;
        self.report_failure(generation, &result);
        result
    }

    pub async fn read(&self, request_id: &str) -> Result<RequestState, AccessError> {
        let generation = self.client.request_generation();
        let result = self.client.read_request_ws(request_id).await;
        self.report_failure(generation, &result);
        result
    }

    pub async fn heartbeat(&self, request_id: &str) -> Result<(), AccessError> {
        self.client.heartbeat_request_ws(request_id).await
    }
}

/// Slot holding the live request-lane handle of a connection.
pub struct RequestLaneSlot {
    inner: std::sync::Mutex<Option<RequestLaneClient>>,
}

impl Default for RequestLaneSlot {
    fn default() -> Self {
        Self {
            inner: std::sync::Mutex::new(None),
        }
    }
}

impl RequestLaneSlot {
    pub(crate) fn set(&self, lane: RequestLaneClient) {
        *self.inner.lock().expect("ws request lane slot") = Some(lane);
    }

    pub(crate) fn clear(&self) {
        *self.inner.lock().expect("ws request lane slot") = None;
    }

    pub(crate) fn get(&self) -> Option<RequestLaneClient> {
        self.inner.lock().expect("ws request lane slot").clone()
    }
}

/// The one WebSocket query publisher for a device connection.
///
/// A query is a reliable PUBLISH frame carrying the request identity as its
/// correlation and the request deadline as its expiry. The publisher never
/// waits for a reply itself: the connection owner registers a waiter before
/// calling it.
pub struct QueryPublisher {
    pub(super) outbound: mpsc::Sender<Frame>,
    pub(super) query_channel: String,
    pub(super) frame_bytes: u64,
}

impl QueryPublisher {
    /// Positive whole-second lifetime for a deadline. `None` means the
    /// deadline already elapsed and the publication must be skipped.
    pub fn remaining_expiry_seconds(expires_at_unix_ms: i64, now_unix_ms: i64) -> Option<u32> {
        let remaining_ms = expires_at_unix_ms.saturating_sub(now_unix_ms);
        if remaining_ms <= 0 {
            return None;
        }
        let seconds = (remaining_ms as u64).div_ceil(1_000);
        Some(u32::try_from(seconds).unwrap_or(u32::MAX))
    }

    /// Publish one query. The caller owns waiter registration, identity checks
    /// and the application deadline; this only encodes the wire fields.
    pub(crate) async fn publish(&self, request: &HostRequest) -> Result<u32, AccessError> {
        let Some(expiry) =
            Self::remaining_expiry_seconds(request.expires_at_unix_ms, crate::util::now_unix_ms())
        else {
            return Err(AccessError::timeout());
        };
        let frame = Frame {
            kind: Some(FrameType::Publish),
            flags: FLAG_RELIABLE,
            deadline_unix_ms: u64::try_from(request.expires_at_unix_ms).unwrap_or(0),
            channel: self.query_channel.clone(),
            correlation: request.request_id.as_bytes().to_vec(),
            body: request.encode_to_vec(),
            ..Frame::default()
        };
        let encoded = frame.encode()?;
        if encoded.len() as u64 > self.frame_bytes {
            return Err(AccessError::protocol(
                "query exceeds the WebSocket frame budget",
            ));
        }
        match tokio::time::timeout(WRITE_TIMEOUT, self.outbound.send(frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(AccessError::transport("WebSocket query publish failed")),
            Err(_) => {
                return Err(AccessError::wait_timeout(
                    "WebSocket query publish timed out",
                ))
            }
        }
        Ok(expiry)
    }
}

/// One reply on the durable request lane.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub(super) enum RequestLaneReply {
    Receipt(RequestReceipt),
    State(RequestState),
    HeartbeatAck,
    /// Access answered with an application status instead of a payload.
    /// `503` is retryable; every other non-zero status is terminal for the
    /// addressed request.
    Failure {
        terminal: bool,
        status: Option<u16>,
        detail: &'static str,
        /// Optional reason and backoff hint carried next to the status.
        hint: LaneHint,
    },
}

/// The optional `reason` and `retry_after_ms` of a lane status frame. Both are
/// zero when Access sent neither, and old peers never set them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct LaneHint {
    pub(super) reason: u32,
    pub(super) retry_after_ms: u32,
}

/// The lane a reply arrived on. It must match the kind of waiter it completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum RequestLane {
    Receipt,
    State,
    HeartbeatAck,
}

pub(super) type RequestLaneResult = Result<RequestLaneReply, AccessError>;

pub(super) type RequestWaiterSender = oneshot::Sender<RequestLaneResult>;

pub(super) type RequestWaiterEntry = (u64, RequestWaiterSender);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct RequestWaiterKey {
    generation: u64,
    request_id: String,
    lane: RequestLane,
}

/// Pending durable request-lane calls, matched on connection generation,
/// request id and reply lane. Concurrent callers for one key share a single
/// entry: the one reply completes all of them instead of rejecting a duplicate
/// as a protocol error. A reply from another generation or lane can never
/// complete a waiter.
#[derive(Default)]
pub(super) struct RequestWaiters {
    entries: Mutex<HashMap<RequestWaiterKey, Vec<RequestWaiterEntry>>>,
    next_id: AtomicU64,
}

pub(super) struct RequestWaiterGuard<'a> {
    waiters: &'a RequestWaiters,
    key: RequestWaiterKey,
    id: u64,
}

impl Drop for RequestWaiterGuard<'_> {
    fn drop(&mut self) {
        let mut entries = self.waiters.entries.lock().expect("request waiters");
        if let Some(waiters) = entries.get_mut(&self.key) {
            waiters.retain(|(id, _)| *id != self.id);
            if waiters.is_empty() {
                entries.remove(&self.key);
            }
        }
    }
}

impl RequestWaiters {
    pub(super) fn register(
        &self,
        generation: u64,
        request_id: &str,
        lane: RequestLane,
    ) -> Result<(RequestWaiterGuard<'_>, oneshot::Receiver<RequestLaneResult>), AccessError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        let key = RequestWaiterKey {
            generation,
            request_id: request_id.to_owned(),
            lane,
        };
        self.entries
            .lock()
            .expect("request waiters")
            .entry(key.clone())
            .or_default()
            .push((id, sender));
        Ok((
            RequestWaiterGuard {
                waiters: self,
                key,
                id,
            },
            receiver,
        ))
    }

    /// Complete every waiter sharing this generation, request id and lane.
    pub(super) fn dispatch(
        &self,
        generation: u64,
        lane: RequestLane,
        request_id: &str,
        reply: RequestLaneReply,
    ) {
        let waiters = {
            let key = RequestWaiterKey {
                generation,
                request_id: request_id.to_owned(),
                lane,
            };
            self.entries.lock().expect("request waiters").remove(&key)
        };
        if let Some(waiters) = waiters {
            for (_, sender) in waiters {
                let _ = sender.send(Ok(reply.clone()));
            }
        }
    }

    /// Fail every pending waiter for this generation and request id immediately
    /// (for example when Access rejects a publish with a non-zero TYPE_ACK).
    /// The failed request spans all of its lanes.
    pub(super) fn fail_request(&self, generation: u64, request_id: &str, error: AccessError) {
        let failed = {
            let mut entries = self.entries.lock().expect("request waiters");
            let mut failed = Vec::new();
            entries.retain(|key, waiters| {
                if key.generation == generation && key.request_id == request_id {
                    failed.append(waiters);
                    false
                } else {
                    true
                }
            });
            failed
        };
        for (_, sender) in failed {
            let _ = sender.send(Err(error.clone()));
        }
    }

    /// Fail every pending call. Callers may retry with the same request id; the
    /// durable store makes a repeated submission idempotent.
    pub(super) fn fail_all(&self, failure: &impl Fn() -> AccessError) {
        let entries = std::mem::take(&mut *self.entries.lock().expect("request waiters"));
        for (_, waiters) in entries {
            for (_, sender) in waiters {
                let _ = sender.send(Err(failure()));
            }
        }
    }
}

/// The live connection's request-lane publish handle.
pub(super) struct RequestHandle {
    pub(super) outbound: mpsc::Sender<Frame>,
    pub(super) generation: u64,
    pub(super) frame_bytes: u64,
}

/// Mutable slot the connection fills with its request-lane handle. A call
/// attempted while the lane is down fails fast instead of hanging.
#[derive(Default)]
pub(super) struct RequestSlot {
    inner: Mutex<Option<Arc<RequestHandle>>>,
}

impl RequestSlot {
    pub(super) fn set(&self, handle: RequestHandle) {
        *self.inner.lock().expect("request slot") = Some(Arc::new(handle));
    }

    pub(super) fn clear(&self) {
        *self.inner.lock().expect("request slot") = None;
    }

    pub(super) fn get(&self) -> Option<Arc<RequestHandle>> {
        self.inner.lock().expect("request slot").clone()
    }
}

/// Map an Access reply status to the client error taxonomy: retryable statuses
/// stay transport errors, every other status is terminal for that request.
///
/// A `503` that names `quota_exhausted` is the one retryable status that is
/// not a transport error. It is a cost-control block, not an outage: callers
/// must not retry it immediately, and it never reads as lost authority.
pub(super) fn reply_failure(
    terminal: bool,
    status: Option<u16>,
    detail: &'static str,
    hint: LaneHint,
) -> AccessError {
    if !terminal && status == Some(503) && hint.reason == QUOTA_REASON_CODE {
        let mut error = AccessError::protocol(detail);
        error.status = status;
        error.code = Some(whalerein_proto::ErrorCode::QuotaExhausted);
        error.reason = QUOTA_EXHAUSTED_REASON.to_owned();
        error.retry_after_ms = (hint.retry_after_ms != 0).then_some(hint.retry_after_ms);
        return error;
    }
    if terminal {
        let mut error = AccessError::protocol(detail);
        error.status = status;
        error.code = match status {
            Some(403) => Some(whalerein_proto::ErrorCode::Forbidden),
            Some(404) => Some(whalerein_proto::ErrorCode::NotFound),
            Some(409) => Some(whalerein_proto::ErrorCode::Conflict),
            _ => None,
        };
        error
    } else {
        AccessError::transport("the WebSocket request lane is temporarily unavailable")
    }
}

/// Turn a non-zero Access reply status into a lane failure. Zero means the
/// frame carries a payload instead.
#[cfg(test)]
pub(super) fn status_reply(error_code: u32) -> Option<RequestLaneReply> {
    status_reply_with(error_code, 0, 0)
}

/// Like `status_reply`, keeping the optional reason and retry hint.
pub(super) fn status_reply_with(
    error_code: u32,
    reason: u32,
    retry_after_ms: u32,
) -> Option<RequestLaneReply> {
    (error_code != 0).then_some(RequestLaneReply::Failure {
        terminal: error_code != REPLY_RETRYABLE,
        status: u16::try_from(error_code).ok(),
        detail: "Access reported a request lane status",
        hint: LaneHint {
            reason,
            retry_after_ms,
        },
    })
}

/// Channel names. A client may only subscribe to channels it owns; the server
/// derives the allow-list from the verified principal.
pub fn device_event_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/event")
}

pub fn device_notice_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/notice")
}

pub fn device_live_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/live")
}

pub fn device_query_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/query")
}

pub fn device_reply_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/reply")
}

/// Device-to-Access durable command submission lane.
pub fn device_command_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/command")
}

/// Device-to-Access authoritative request read lane.
pub fn device_read_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/read")
}

/// Device-to-Access client-lease heartbeat lane.
pub fn device_heartbeat_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/heartbeat")
}

/// Access-to-device submission receipt lane.
pub fn device_receipt_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/receipt")
}

/// Access-to-device authoritative request state lane.
pub fn device_state_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/state")
}

/// Access-to-device heartbeat acknowledgement lane.
pub fn device_heartbeat_ack_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/heartbeat-ack")
}

/// Per-Host Hub presence feed. Access auto-subscribes every Device bound to the
/// Host and pushes a one-byte snapshot (`1` online, `0` offline) on
/// registration, then a reliable transition on every presence change.
pub fn presence_channel(host_id: &str) -> String {
    format!("presence/{host_id}")
}
