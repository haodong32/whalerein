//! WebSocket device connection.
//!
//! The device subscribes to its own control event, notice and reply channels
//! reliably and to its live preview channel best-effort, and publishes its
//! receive advertisement after every successful connection. Connection state
//! lives in `runtime` memory; this module never writes it to disk. A revoked
//! device stops reconnecting when the caller's stop predicate becomes true.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::{
    connect_async_tls_with_config, connect_async_with_config, Connector, MaybeTlsStream,
};
use url::Url;
use whalerein_endpoint::EndpointError;
use whalerein_proto::{
    EventEnvelope, HostRequest, HostResult, RequestReceipt, RequestState, RequestStateNotice,
};

use super::http::QUOTA_EXHAUSTED_REASON;
use super::transport::{self, TransportBudget};
use super::AccessError;
use crate::diagnostics::journal::{DiagnosticKind, Diagnostics};

/// The one accepted subprotocol version.
pub const WS_SUBPROTOCOL: &str = "whalerein.v1";
/// Optional upgrade response header carrying the bound Host's initial presence
/// (`"1"` online, `"0"` offline) on the 101 response.
const HOST_ONLINE_HEADER: &str = "x-whalerein-host-online";
/// Bounded pong deadline after a platform connectivity change (`network_restored`)
/// probes a live WebSocket for a half-open TCP drop.
const CONNECTIVITY_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// A hard-disconnected device must be observable promptly; the connection
/// sends a protocol ping on this cadence so a dead peer is detected without
/// waiting for TCP.
///
/// 15 s keeps half-open detection inside half a minute while leaving the
/// peer a full interval to answer before the read timeout below fires. The
/// resulting idle budget is [`idle_timeout`] = 3 x ping = 45 s at the default.
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(15);
/// How long the peer may stay silent before the ping tick treats the channel as
/// idle. Kept at three ping intervals so a single missed pong does not end a
/// connection, and used instead of a bare constant so a custom `ping_interval`
/// scales both the cadence and the idle budget together.
fn idle_timeout(ping_interval: Duration) -> Duration {
    ping_interval.saturating_mul(3)
}
/// Read deadline for silence from the peer, derived from the ping cadence.
///
/// The client pings every `ping_interval`, and every WebSocket peer must answer
/// a ping with a pong, so a healthy but quiet channel has inbound traffic at most
/// one interval apart plus one RTT (milliseconds on the same origin). The
/// deadline is three intervals -- 45 s at the default 15 s cadence: a single lost
/// or delayed pong leaves a gap of two intervals, still inside the budget, while
/// three consecutive silent intervals declare the channel half-open. It is
/// strictly greater than `2 x ping_interval` for every cadence, so one missed
/// pong can never end a healthy channel.
fn read_timeout(ping_interval: Duration) -> Duration {
    ping_interval.saturating_mul(3)
}
/// Reauthentication cadence. A permit lives at most five minutes, so a fresh
/// permit is presented well before it expires.
pub const DEFAULT_REAUTH_INTERVAL: Duration = Duration::from_secs(120);
pub const BACKOFF_BASE: Duration = Duration::from_millis(500);
pub const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// Upper bound for the TCP + TLS + WebSocket upgrade handshake.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A connection must stay usable this long before it resets reconnect backoff.
/// A peer that accepts and immediately closes (1012/4408/EOF) keeps escalating
/// instead of being retried at the base delay forever.
pub const STABLE_CONNECTION: Duration = Duration::from_secs(30);
/// A healthy post-handshake pong or reliable ACK may reset backoff earlier, but
/// never inside this minimum window.
pub const STABLE_HEALTHY_MIN: Duration = Duration::from_secs(5);
/// Upper bound for one durable request-lane submission or authoritative read.
const REQUEST_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for one socket write or queue handoff. A peer that stops
/// reading must fail the connection instead of freezing reads, pings and RPCs.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Access reply status meaning "try again": every other non-zero status is a
/// terminal outcome for the addressed request.
const REPLY_RETRYABLE: u32 = 503;
/// `ErrorCode.quota_exhausted`: the only reason that changes how a retryable
/// status is handled.
const QUOTA_REASON_CODE: u32 = whalerein_proto::ErrorCode::QuotaExhausted as u32;
/// Client-lease heartbeats are short and idempotent.
const HEARTBEAT_RPC_TIMEOUT: Duration = Duration::from_secs(2);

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

/// Connection settings for the Device WebSocket transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsSettings {
    /// Absolute `ws://` or `wss://` endpoint including [`whalerein_endpoint::WS_PATH`].
    pub endpoint: Url,
    pub ca_pem: Option<Vec<u8>>,
    /// Platform anchors supplied as data when Rust cannot enumerate the
    /// platform store itself. Ignored in custom mode.
    pub platform_roots: Option<Vec<u8>>,
    pub ping_interval: Duration,
    /// When set, a fresh permit is presented in-band before the old one
    /// expires. Without it the connection is re-established after a 4401 close.
    pub reauth_interval: Option<Duration>,
    pub(crate) budget: TransportBudget,
}

impl WsSettings {
    /// Derive the WebSocket endpoint from the Access URL.
    ///
    /// The WebSocket listener shares the public origin with HTTPS, so `https`
    /// becomes `wss` on the same host and port with [`whalerein_endpoint::WS_PATH`].
    ///
    /// The raw URL must name an explicit authority; hostless and
    /// backslash-ambiguous spellings are rejected before `Url` normalization.
    ///
    /// Kept as the strict default; the instance-scoped path selects the policy
    /// with [`WsSettings::from_access_url_with_policy`].
    #[allow(dead_code)]
    pub fn from_access_url(value: &str) -> Result<Self, AccessError> {
        Self::from_access_url_with_policy(
            value,
            whalerein_endpoint::TransportSecurityPolicy::StrictHttps,
        )
    }

    /// Derive the WebSocket endpoint under an explicit transport policy.
    ///
    /// A Standalone instance bound to a plaintext Access origin derives a
    /// plaintext endpoint on the same host and port; the scheme is never
    /// silently rewritten in either direction.
    pub fn from_access_url_with_policy(
        value: &str,
        policy: whalerein_endpoint::TransportSecurityPolicy,
    ) -> Result<Self, AccessError> {
        let endpoint = whalerein_endpoint::websocket_from_access_with_policy(value, policy)
            .map_err(access_url_error)?;
        Ok(Self {
            endpoint,
            ca_pem: None,
            platform_roots: None,
            ping_interval: DEFAULT_PING_INTERVAL,
            reauth_interval: Some(DEFAULT_REAUTH_INTERVAL),
            budget: TransportBudget::default(),
        })
    }

    /// Parse an explicit endpoint. `ws`/`wss` and `http`/`https` are accepted;
    /// the path is always normalized to [`whalerein_endpoint::WS_PATH`].
    /// Kept as the strict default; the instance-scoped path selects the policy
    /// with [`WsSettings::parse_with_policy`].
    #[allow(dead_code)]
    pub fn parse(value: &str) -> Result<Self, AccessError> {
        Self::parse_with_policy(
            value,
            whalerein_endpoint::TransportSecurityPolicy::StrictHttps,
        )
    }

    /// Parse an explicit endpoint under an explicit transport policy.
    pub fn parse_with_policy(
        value: &str,
        policy: whalerein_endpoint::TransportSecurityPolicy,
    ) -> Result<Self, AccessError> {
        let endpoint = whalerein_endpoint::normalized_websocket_url_with_policy(value, policy)
            .map_err(websocket_endpoint_error)?;
        Ok(Self {
            endpoint,
            ca_pem: None,
            platform_roots: None,
            ping_interval: DEFAULT_PING_INTERVAL,
            reauth_interval: Some(DEFAULT_REAUTH_INTERVAL),
            budget: TransportBudget::default(),
        })
    }

    pub fn with_ca(mut self, ca_pem: Option<Vec<u8>>) -> Self {
        self.ca_pem = ca_pem;
        self
    }

    pub fn with_platform_roots(mut self, platform_roots: Option<Vec<u8>>) -> Self {
        self.platform_roots = platform_roots;
        self
    }

    pub(crate) fn with_transport_budget(mut self, budget: TransportBudget) -> Self {
        self.budget = budget;
        self
    }

    fn client_config(&self) -> Result<Arc<rustls::ClientConfig>, AccessError> {
        super::tls::client_config(self.ca_pem.as_deref(), self.platform_roots.as_deref(), &[])
    }

    /// True when the endpoint requires TLS.
    fn secure(&self) -> bool {
        self.endpoint.scheme() == "wss"
    }
}

/// Map one shared endpoint rejection into the Access URL error vocabulary.
fn access_url_error(error: EndpointError) -> AccessError {
    AccessError::protocol(match error {
        EndpointError::MissingHost => "Access URL has no host",
        EndpointError::Credentials => "Access URL must not carry credentials",
        EndpointError::ZeroPort => "Access URL port must not be zero",
        EndpointError::UnsupportedScheme => "unsupported Access URL scheme",
        _ => "invalid Access URL",
    })
}

/// Map one shared endpoint rejection into the WebSocket endpoint vocabulary.
fn websocket_endpoint_error(error: EndpointError) -> AccessError {
    AccessError::protocol(match error {
        EndpointError::MissingHost => "WebSocket URL has no host",
        EndpointError::Credentials => "WebSocket URL must not carry credentials",
        EndpointError::ZeroPort => "WebSocket URL port must not be zero",
        EndpointError::UnsupportedScheme => "unsupported WebSocket URL scheme",
        _ => "invalid WebSocket endpoint",
    })
}

/// Logical delivery class of one received envelope. The class is selected by
/// channel; both classes share one authenticated connection and the same
/// encrypted envelope type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryClass {
    /// Ordered, acknowledged, durable control.
    Control,
    /// Fire-and-forget derived preview.
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsConnectionEvent {
    /// A WebSocket session exists. The connection is not usable yet.
    Connected { generation: u64 },
    /// Every subscription is installed; queries may be published.
    Subscribed { generation: u64 },
    /// The Hub presence Access pushes on `presence/{host_id}`: a one-byte
    /// snapshot right after registration and a reliable transition whenever the
    /// Hub starts or stops. This is the authority for "is the Hub running",
    /// independent of whether the relay itself is subscribed.
    HostPresence { online: bool },
    /// The WebSocket session ended. Waiters bound to the old generation fail.
    Disconnected,
}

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
    fn set(&self, publisher: Arc<QueryPublisher>) {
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

    fn report_failure<T>(&self, generation: Option<u64>, result: &Result<T, AccessError>) {
        let (Some(generation), Some(reporter), Err(error)) =
            (generation, &self.fault_reporter, result)
        else {
            return;
        };
        if !error.is_retryable_transport() {
            return;
        }
        let reason = match error.kind {
            super::AccessErrorKind::WaitTimeout => "reply_timeout",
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
    outbound: mpsc::Sender<Frame>,
    query_channel: String,
    frame_bytes: u64,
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
enum RequestLaneReply {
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
struct LaneHint {
    reason: u32,
    retry_after_ms: u32,
}

/// The lane a reply arrived on. It must match the kind of waiter it completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RequestLane {
    Receipt,
    State,
    HeartbeatAck,
}

type RequestLaneResult = Result<RequestLaneReply, AccessError>;
type RequestWaiterSender = oneshot::Sender<RequestLaneResult>;
type RequestWaiterEntry = (u64, RequestWaiterSender);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RequestWaiterKey {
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
struct RequestWaiters {
    entries: Mutex<HashMap<RequestWaiterKey, Vec<RequestWaiterEntry>>>,
    next_id: AtomicU64,
}

struct RequestWaiterGuard<'a> {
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
    fn register(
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
    fn dispatch(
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
    fn fail_request(&self, generation: u64, request_id: &str, error: AccessError) {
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
    fn fail_all(&self, failure: &impl Fn() -> AccessError) {
        let entries = std::mem::take(&mut *self.entries.lock().expect("request waiters"));
        for (_, waiters) in entries {
            for (_, sender) in waiters {
                let _ = sender.send(Err(failure()));
            }
        }
    }
}

/// The live connection's request-lane publish handle.
struct RequestHandle {
    outbound: mpsc::Sender<Frame>,
    generation: u64,
    frame_bytes: u64,
}

/// Mutable slot the connection fills with its request-lane handle. A call
/// attempted while the lane is down fails fast instead of hanging.
#[derive(Default)]
struct RequestSlot {
    inner: Mutex<Option<Arc<RequestHandle>>>,
}

impl RequestSlot {
    fn set(&self, handle: RequestHandle) {
        *self.inner.lock().expect("request slot") = Some(Arc::new(handle));
    }

    fn clear(&self) {
        *self.inner.lock().expect("request slot") = None;
    }

    fn get(&self) -> Option<Arc<RequestHandle>> {
        self.inner.lock().expect("request slot").clone()
    }
}

/// Consecutive 4401/4402 disconnects tolerated before the client fails closed.
const MAX_PERMIT_REJECTIONS: u32 = 3;
/// Consecutive HTTP 404/405/426 upgrades tolerated before the client stops
/// retrying. A rolling deploy can briefly route to an old Access node or an
/// ingress that does not serve `/v1/ws` yet, so one refused upgrade is not
/// evidence that this build speaks the wrong protocol; three in a row are.
const MAX_ENDPOINT_REFUSALS: u32 = 3;
/// The WebSocket layer starts a renewal when one third of the permit TTL is
/// left. The shared account policy may still consider the permit fresh at that
/// instant (its lead is capped), so the WS layer retries on this cadence until
/// a newly minted permit is observed.
const PERMIT_RENEW_TTL_DIVISOR: u64 = 3;
const PERMIT_RENEW_RETRY: Duration = Duration::from_secs(10);
/// Upper bound for one asynchronous renewal attempt. A stuck SecretStore or
/// Cloud call must not keep the connection without a fresh permit forever.
const PERMIT_RENEW_TIMEOUT: Duration = Duration::from_secs(8);

/// The boxed future returned by a [`PermitRefreshFn`].
pub type PermitRefreshFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = PermitRefresh> + Send>>;
/// Asynchronous permit source. It runs outside the WebSocket select loop so a
/// blocking Keychain/Keystore read or a Cloud renewal round trip never stalls
/// reads, pings or ACKs.
pub type PermitRefreshFn = Arc<dyn Fn() -> PermitRefreshFuture + Send + Sync>;

/// Outcome of one asynchronous permit lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermitRefresh {
    /// The account store returned a permit and its server-issued expiry. The
    /// value may equal the one already presented while the shared renewal
    /// policy still considers it fresh.
    Fresh { token: String, expires_at: u64 },
    /// No permit is available yet (renewal in flight or a transient failure).
    /// The connection stays recoverable and retries with backoff.
    Pending,
    /// The Cloud session can no longer mint a permit. Fail closed.
    Rejected,
}

/// Seconds until the WebSocket renewal attempt: one third of the permit TTL.
fn permit_renew_delay(expires_at: u64, now: u64) -> Duration {
    let ttl = expires_at.saturating_sub(now);
    let lead = (ttl / PERMIT_RENEW_TTL_DIVISOR).max(1);
    Duration::from_secs(expires_at.saturating_sub(lead).saturating_sub(now).max(1))
}

/// Decide what to do after a permit rejection. Returns the new consecutive
/// rejection count when a reconnect may proceed with a fresh permit, or `None`
/// when the client must fail closed: no fresh permit is available, or Access
/// has rejected every refreshed permit too many times in a row.
fn next_permit_rejection(rejections: u32, refreshed: bool) -> Option<u32> {
    if !refreshed {
        return None;
    }
    let next = rejections.saturating_add(1);
    if next >= MAX_PERMIT_REJECTIONS {
        None
    } else {
        Some(next)
    }
}

/// Count one consecutive "the endpoint is not here" upgrade refusal. Returns
/// the new count while the endpoint may still appear, or `None` once the bound
/// is reached and the refusal is positive evidence of an incompatible
/// deployment.
fn next_endpoint_refusal(refusals: u32) -> Option<u32> {
    let next = refusals.saturating_add(1);
    (next < MAX_ENDPOINT_REFUSALS).then_some(next)
}

/// Live device event connection. `run` reconnects with backoff until the stop
/// predicate returns true or the event handler asks to stop.
pub struct DeviceWsClient {
    settings: WsSettings,
    host_id: String,
    device_id: String,
    token: std::sync::Mutex<String>,
    diagnostics: Arc<Diagnostics>,
    /// Per-connection identity. Two processes for the same device must not
    /// replace each other's connection; the device id still scopes channels,
    /// credentials and presence.
    connection_id: String,
    session_id: Option<String>,
    permit_refresh: Option<PermitRefreshFn>,
    /// Server-issued expiry (Unix seconds) of the presented permit, updated by
    /// every renewal. `None` for a standalone device token.
    permit_expires_at: std::sync::Mutex<Option<u64>>,
    /// True once a renewal replaced the permit. A repeated rejection with such
    /// a permit is a contract failure, not "no fresh permit yet".
    permit_renewed: std::sync::atomic::AtomicBool,
    /// One TLS configuration per client. The CA bundle and platform roots are
    /// immutable, so rebuilding them on every reconnect only wastes work.
    tls: tokio::sync::OnceCell<Arc<rustls::ClientConfig>>,
    requests: Arc<RequestWaiters>,
    request_slot: Arc<RequestSlot>,
    /// Generation-scoped retirement signal from the connection owner.
    recycle: Option<watch::Receiver<Recycle>>,
    /// Per-Host connectivity wake-up from `Runtime::subscribe_connectivity`.
    /// Interrupts reconnect backoff sleeps and probes live sockets on network
    /// transitions (e.g. Wi-Fi <-> 5G) so half-open TCP links recover in seconds.
    connectivity_wake: Option<watch::Receiver<u64>>,
}

impl DeviceWsClient {
    #[cfg(any(test, feature = "protocol-testing"))]
    pub fn new(
        settings: WsSettings,
        host_id: impl Into<String>,
        device_id: impl Into<String>,
        token: impl Into<String>,
    ) -> Self {
        Self::with_diagnostics(settings, host_id, device_id, token, Arc::default())
    }

    pub(crate) fn with_diagnostics(
        settings: WsSettings,
        host_id: impl Into<String>,
        device_id: impl Into<String>,
        token: impl Into<String>,
        diagnostics: Arc<Diagnostics>,
    ) -> Self {
        let device_id = device_id.into();
        Self {
            settings,
            host_id: host_id.into(),
            connection_id: format!("device-{}-{}", device_id, crate::util::random_id(6)),
            device_id,
            token: std::sync::Mutex::new(token.into()),
            session_id: None,
            permit_refresh: None,
            permit_expires_at: std::sync::Mutex::new(None),
            permit_renewed: std::sync::atomic::AtomicBool::new(false),
            tls: tokio::sync::OnceCell::new(),
            diagnostics,
            requests: Arc::new(RequestWaiters::default()),
            request_slot: Arc::new(RequestSlot::default()),
            recycle: None,
            connectivity_wake: None,
        }
    }

    pub(crate) fn with_cloud_session(mut self, id: String) -> Self {
        self.connection_id = format!("session-{id}-{}", crate::util::random_id(6));
        self.session_id = Some(id);
        self
    }

    /// Supply an asynchronous permit source for proactive renewal and in-band
    /// reauthentication. The callback runs off the read loop.
    pub fn with_permit_refresh(mut self, refresh: PermitRefreshFn) -> Self {
        self.permit_refresh = Some(refresh);
        self
    }

    /// Record the server-issued expiry of the permit handed to the connection.
    pub fn with_permit_expiry(self, expires_at: u64) -> Self {
        self.set_permit_expiry(expires_at);
        self
    }

    /// Listen for generation-scoped retirement requests from the owner.
    pub(crate) fn with_recycle(mut self, recycle: watch::Receiver<Recycle>) -> Self {
        self.recycle = Some(recycle);
        self
    }

    /// Listen for per-Host connectivity wake-ups (`NetworkRestored` /
    /// `reset_reconnect`) to cut reconnect backoff sleeps and probe live
    /// sockets for half-open TCP drops.
    pub(crate) fn with_connectivity_wake(mut self, wake: watch::Receiver<u64>) -> Self {
        self.connectivity_wake = Some(wake);
        self
    }

    /// Generation of the currently published request-lane handle, if any.
    pub(crate) fn request_generation(&self) -> Option<u64> {
        self.request_slot.get().map(|handle| handle.generation)
    }

    /// The permit this client presents on the next connect or reauth.
    fn current_token(&self) -> String {
        self.token.lock().expect("ws permit store").clone()
    }

    fn permit_expiry(&self) -> Option<u64> {
        *self.permit_expires_at.lock().expect("ws permit expiry")
    }

    fn set_permit_expiry(&self, expires_at: u64) {
        if expires_at > 0 {
            *self.permit_expires_at.lock().expect("ws permit expiry") = Some(expires_at);
        }
    }

    /// Replace the presented permit after a refresh. A replacement marks the
    /// permit as renewed so a later rejection is not mistaken for "no fresh
    /// permit yet".
    fn replace_token(&self, token: String) {
        *self.token.lock().expect("ws permit store") = token;
        self.permit_renewed
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn permit_was_renewed(&self) -> bool {
        self.permit_renewed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn note_connection_stable(&self) {
        self.permit_renewed
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Ask the asynchronous source for the stored permit. Returns `Fresh` with
    /// a newly presented value, `Pending` when the stored permit equals the one
    /// already presented (the shared policy has not minted yet), or `Rejected`
    /// when the Cloud session can no longer mint a permit.
    async fn refresh_permit(&self) -> PermitRefresh {
        let Some(refresh) = &self.permit_refresh else {
            return PermitRefresh::Pending;
        };
        let outcome = tokio::time::timeout(PERMIT_RENEW_TIMEOUT, refresh()).await;
        match outcome {
            Ok(PermitRefresh::Fresh { token, expires_at }) if !token.is_empty() => {
                self.set_permit_expiry(expires_at);
                if token == self.current_token() {
                    PermitRefresh::Pending
                } else {
                    self.replace_token(token.clone());
                    PermitRefresh::Fresh { token, expires_at }
                }
            }
            Ok(PermitRefresh::Rejected) => PermitRefresh::Rejected,
            Ok(_) | Err(_) => PermitRefresh::Pending,
        }
    }

    /// Present the current permit in-band. Called on the periodic REAUTH cadence
    /// and immediately when a renewal publishes a new value.
    async fn send_reauth(&self, sink: &mut Sink, token: &str) -> Result<(), AccessError> {
        let frame = Frame {
            kind: Some(FrameType::Reauth),
            body: token.as_bytes().to_vec(),
            ..Frame::default()
        };
        self.send_frame(sink, frame).await
    }

    pub fn event_channel(&self) -> String {
        device_event_channel(&self.host_id, &self.device_id)
    }

    pub fn notice_channel(&self) -> String {
        device_notice_channel(&self.host_id, &self.device_id)
    }

    pub fn live_channel(&self) -> String {
        device_live_channel(&self.host_id, &self.device_id)
    }

    pub fn query_channel(&self) -> String {
        device_query_channel(&self.host_id, &self.device_id)
    }

    pub fn reply_channel(&self) -> String {
        device_reply_channel(&self.host_id, &self.device_id)
    }

    pub fn command_channel(&self) -> String {
        device_command_channel(&self.host_id, &self.device_id)
    }

    pub fn read_channel(&self) -> String {
        device_read_channel(&self.host_id, &self.device_id)
    }

    pub fn heartbeat_channel(&self) -> String {
        device_heartbeat_channel(&self.host_id, &self.device_id)
    }

    pub fn receipt_channel(&self) -> String {
        device_receipt_channel(&self.host_id, &self.device_id)
    }

    pub fn state_channel(&self) -> String {
        device_state_channel(&self.host_id, &self.device_id)
    }

    pub fn heartbeat_ack_channel(&self) -> String {
        device_heartbeat_ack_channel(&self.host_id, &self.device_id)
    }

    /// Per-Host Hub presence channel Access auto-subscribes for every bound
    /// Device. It carries no ciphertext envelope: the body is exactly one byte
    /// (`1` online, `0` offline).
    pub fn presence_channel(&self) -> String {
        presence_channel(&self.host_id)
    }

    fn request_handle(&self) -> Result<Arc<RequestHandle>, AccessError> {
        self.request_slot
            .get()
            .ok_or_else(|| AccessError::transport("the WebSocket request lane is not connected"))
    }

    /// One durable request-lane call: register the waiter, publish the frame,
    /// and wait for the reply on the matching reply lane.
    async fn request_lane_call(
        &self,
        lane: RequestLane,
        channel: String,
        request_id: &str,
        body: Vec<u8>,
        deadline_unix_ms: u64,
        timeout: Duration,
    ) -> Result<RequestLaneReply, AccessError> {
        let handle = self.request_handle()?;
        let (guard, receiver) = self
            .requests
            .register(handle.generation, request_id, lane)?;
        let frame = Frame {
            kind: Some(FrameType::Publish),
            flags: FLAG_RELIABLE,
            deadline_unix_ms,
            channel,
            correlation: request_id.as_bytes().to_vec(),
            body,
            ..Frame::default()
        };
        let encoded = frame.encode()?;
        if encoded.len() as u64 > handle.frame_bytes {
            return Err(AccessError::protocol(
                "request lane frame exceeds the WebSocket frame budget",
            ));
        }
        match tokio::time::timeout(WRITE_TIMEOUT, handle.outbound.send(frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(AccessError::transport(
                    "WebSocket request lane publish failed",
                ))
            }
            Err(_) => {
                return Err(AccessError::wait_timeout(
                    "WebSocket request lane publish timed out",
                ))
            }
        }
        let outcome = tokio::time::timeout(timeout, receiver).await;
        drop(guard);
        match outcome {
            Ok(Ok(Ok(reply))) => Ok(reply),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(AccessError::transport(
                "the WebSocket request lane reply was dropped",
            )),
            Err(_) => Err(AccessError::wait_timeout(
                "the WebSocket request lane reply timed out",
            )),
        }
    }

    /// Submit one durable command request over the WebSocket request lane.
    /// A repeated call with the same request id is idempotent in Access.
    pub async fn submit_request_ws(
        &self,
        request: &HostRequest,
    ) -> Result<RequestReceipt, AccessError> {
        if request.request_id.is_empty() {
            return Err(AccessError::protocol("request id is required"));
        }
        if request.host_id != self.host_id {
            return Err(AccessError::protocol(
                "request host does not match the WebSocket connection",
            ));
        }
        let deadline = u64::try_from(request.expires_at_unix_ms).unwrap_or(0);
        let reply = self
            .request_lane_call(
                RequestLane::Receipt,
                self.command_channel(),
                &request.request_id,
                request.encode_to_vec(),
                deadline,
                REQUEST_RPC_TIMEOUT,
            )
            .await?;
        let receipt = match reply {
            RequestLaneReply::Receipt(receipt) => receipt,
            RequestLaneReply::Failure {
                terminal,
                status,
                detail,
                hint,
            } => return Err(reply_failure(terminal, status, detail, hint)),
            _ => {
                return Err(AccessError::protocol(
                    "request lane returned the wrong reply kind for a submission",
                ))
            }
        };
        if receipt.request_id != request.request_id {
            return Err(AccessError::protocol("request receipt identity mismatch"));
        }
        if receipt.status == whalerein_proto::OnlineStatus::Rejected as i32 {
            // A rejection that names the durable command id is Access's strict
            // receipt-identity response to a duplicate command id submitted
            // under a new request id. The command layer must recover that
            // durable outcome by command id (WIRE); returning a generic denial
            // here would discard the evidence and look like failed authority.
            if !receipt.command_id.is_empty() {
                return Ok(receipt);
            }
            let (status, code) = match whalerein_proto::ErrorCode::try_from(receipt.error_code) {
                Ok(whalerein_proto::ErrorCode::PayloadTooLarge) => {
                    (413, whalerein_proto::ErrorCode::PayloadTooLarge)
                }
                Ok(whalerein_proto::ErrorCode::ProtocolVersionIncompatible) => {
                    (400, whalerein_proto::ErrorCode::ProtocolVersionIncompatible)
                }
                Ok(whalerein_proto::ErrorCode::InvalidArgument) => {
                    (400, whalerein_proto::ErrorCode::InvalidArgument)
                }
                Ok(code) if code != whalerein_proto::ErrorCode::Unspecified => (403, code),
                _ => (403, whalerein_proto::ErrorCode::Forbidden),
            };
            return Err(AccessError {
                reason: "Access rejected the command request".to_owned(),
                status: Some(status),
                code: Some(code),
                ..AccessError::protocol("command request was rejected")
            });
        }
        Ok(receipt)
    }

    /// Read the authoritative state of one request over the request lane.
    pub async fn read_request_ws(&self, request_id: &str) -> Result<RequestState, AccessError> {
        if request_id.is_empty() {
            return Err(AccessError::protocol("request id is required"));
        }
        let reply = self
            .request_lane_call(
                RequestLane::State,
                self.read_channel(),
                request_id,
                Vec::new(),
                0,
                REQUEST_RPC_TIMEOUT,
            )
            .await?;
        let state = match reply {
            RequestLaneReply::State(state) => state,
            RequestLaneReply::Failure {
                terminal,
                status,
                detail,
                hint,
            } => return Err(reply_failure(terminal, status, detail, hint)),
            _ => {
                return Err(AccessError::protocol(
                    "request lane returned the wrong reply kind for a read",
                ))
            }
        };
        if state.request_id != request_id {
            return Err(AccessError::protocol("request state identity mismatch"));
        }
        Ok(state)
    }

    /// Renew the client lease of one live request over the request lane.
    pub async fn heartbeat_request_ws(&self, request_id: &str) -> Result<(), AccessError> {
        if request_id.is_empty() {
            return Err(AccessError::protocol("request id is required"));
        }
        let reply = self
            .request_lane_call(
                RequestLane::HeartbeatAck,
                self.heartbeat_channel(),
                request_id,
                Vec::new(),
                0,
                HEARTBEAT_RPC_TIMEOUT,
            )
            .await?;
        match reply {
            RequestLaneReply::HeartbeatAck => Ok(()),
            RequestLaneReply::Failure {
                terminal,
                status,
                detail,
                hint,
            } => Err(reply_failure(terminal, status, detail, hint)),
            _ => Err(AccessError::protocol(
                "request lane returned the wrong reply kind for a heartbeat",
            )),
        }
    }

    /// Run the Device connection until stopped.
    ///
    /// After every successful handshake the Device publishes its receive
    /// advertisement, subscribes to the control event, notice, reply and live
    /// channels, and confirms the subscriptions with a protocol ping round
    /// trip. `Subscribed` is emitted only after that round trip, so a query is
    /// never published before its reply subscription is installed. An
    /// envelope, notice or reply with another relay epoch is a hard protocol
    /// mismatch: there is no unframed or dual-class fallback.
    #[allow(clippy::too_many_arguments)]
    pub async fn run<S, E, L, N, R, G>(
        &self,
        mut should_stop: S,
        mut on_event: E,
        mut on_live: L,
        mut on_notice: N,
        mut on_reply: R,
        mut on_state: G,
        publisher: Option<&Arc<PublisherSlot>>,
    ) -> Result<(), AccessError>
    where
        S: FnMut() -> bool,
        E: FnMut(&EventEnvelope) -> bool,
        L: FnMut(&EventEnvelope) -> bool,
        N: FnMut(&RequestStateNotice) -> bool,
        R: FnMut(QueryReply) -> bool,
        G: FnMut(WsConnectionEvent),
    {
        let mut attempt = 0u32;
        let mut generation = 0u64;
        // A rolling deploy can briefly serve 404/405/426 before the new
        // endpoint exists, so those refusals are retried until they repeat.
        let mut endpoint_refusals = 0u32;
        // A permit that Access keeps rejecting must not refresh forever. After
        // this many consecutive 4401/4402 disconnects the client fails closed
        // with an authentication error instead of reconnecting with backoff.
        let mut permit_rejections = 0u32;
        loop {
            if should_stop() {
                return Ok(());
            }
            let outcome = self
                .serve_once(
                    &mut should_stop,
                    &mut on_event,
                    &mut on_live,
                    &mut on_notice,
                    &mut on_reply,
                    &mut on_state,
                    publisher,
                    &mut generation,
                    &mut endpoint_refusals,
                )
                .await;
            match outcome {
                Outcome::Stopped => {
                    self.request_slot.clear();
                    self.requests.fail_all(&|| {
                        AccessError::transport("the WebSocket connection was stopped")
                    });
                    return Ok(());
                }
                Outcome::Terminal(error) => {
                    self.request_slot.clear();
                    self.requests
                        .fail_all(&|| AccessError::transport("the WebSocket connection failed"));
                    return Err(error);
                }
                Outcome::Disconnected {
                    reason,
                    reason_code,
                    bytes,
                    limit,
                    stable: session_stable,
                } => {
                    self.request_slot.clear();
                    self.requests.fail_all(&|| {
                        AccessError::transport("the WebSocket request lane disconnected")
                    });
                    on_state(WsConnectionEvent::Disconnected);
                    if reason == "permit_expired" {
                        // A standalone device token has no renewal source: its
                        // rejection is terminal. A managed permit may simply
                        // not have been renewed yet.
                        if self.permit_refresh.is_none() {
                            return Err(AccessError {
                                code: Some(whalerein_proto::ErrorCode::Unauthorized),
                                ..AccessError::protocol("Access rejected the Device credential")
                            });
                        }
                        // "No fresh permit yet" stays retryable with backoff.
                        // A newly minted permit that Access rejects, or a Cloud
                        // session that can no longer mint one, fails closed.
                        let permit = self.refresh_permit().await;
                        let rejection = match permit {
                            PermitRefresh::Fresh { .. } => true,
                            PermitRefresh::Rejected => {
                                return Err(AccessError {
                                    code: Some(whalerein_proto::ErrorCode::Unauthorized),
                                    ..AccessError::protocol(
                                        "the Cloud session can no longer mint a permit",
                                    )
                                })
                            }
                            // The stored permit still equals the presented one.
                            // It counts as a repeated rejection only when the
                            // presented permit is itself the product of a
                            // renewal; otherwise the shared policy simply has
                            // not minted a replacement yet.
                            PermitRefresh::Pending => self.permit_was_renewed(),
                        };
                        if rejection {
                            let Some(next) = next_permit_rejection(permit_rejections, true) else {
                                return Err(AccessError {
                                    code: Some(whalerein_proto::ErrorCode::Unauthorized),
                                    ..AccessError::protocol(
                                        "Access repeatedly rejected the Device permit",
                                    )
                                });
                            };
                            permit_rejections = next;
                        }
                    } else {
                        permit_rejections = 0;
                    }
                    let delay = if should_stop() {
                        None
                    } else {
                        Some(backoff_delay(attempt, rand::random()))
                    };
                    self.diagnostics.record(DiagnosticKind::WsDisconnected {
                        reason,
                        reason_code,
                        bytes,
                        limit,
                        retry_in_ms: delay.map(|delay| delay.as_millis() as u64),
                    });
                    let Some(delay) = delay else {
                        return Ok(());
                    };
                    let woke_early = match self.connectivity_wake.clone() {
                        Some(mut wake) => {
                            let _ = wake.borrow_and_update();
                            tokio::select! {
                                _ = tokio::time::sleep(delay) => false,
                                changed = wake.changed() => changed.is_ok(),
                            }
                        }
                        None => {
                            tokio::time::sleep(delay).await;
                            false
                        }
                    };
                    // Only a session that stayed usable (or an explicit
                    // network-restored wake) resets the escalation. An
                    // accept-then-close peer keeps backing off.
                    if session_stable || woke_early {
                        attempt = 0;
                        permit_rejections = 0;
                        if session_stable {
                            self.note_connection_stable();
                        }
                    } else {
                        attempt = attempt.saturating_add(1);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn serve_once<S, E, L, N, R, G>(
        &self,
        should_stop: &mut S,
        on_event: &mut E,
        on_live: &mut L,
        on_notice: &mut N,
        on_reply: &mut R,
        on_state: &mut G,
        publisher: Option<&Arc<PublisherSlot>>,
        generation: &mut u64,
        endpoint_refusals: &mut u32,
    ) -> Outcome
    where
        S: FnMut() -> bool,
        E: FnMut(&EventEnvelope) -> bool,
        L: FnMut(&EventEnvelope) -> bool,
        N: FnMut(&RequestStateNotice) -> bool,
        R: FnMut(QueryReply) -> bool,
        G: FnMut(WsConnectionEvent),
    {
        let request = match self.authenticated_request(&self.current_token()) {
            Ok(request) => request,
            Err(error) => return Outcome::Terminal(error),
        };
        let (socket, initial_host_online) = match self.connect(request).await {
            Ok(connected) => {
                // The endpoint exists, so earlier refusals were not
                // consecutive evidence of an incompatible deployment.
                *endpoint_refusals = 0;
                connected
            }
            Err(error) if is_endpoint_refusal(&error) => {
                let Some(next) = next_endpoint_refusal(*endpoint_refusals) else {
                    return Outcome::Terminal(endpoint_incompatible(&error));
                };
                *endpoint_refusals = next;
                return disconnected_from(&error, false);
            }
            Err(error)
                if self.permit_refresh.is_some()
                    && error.status == Some(401)
                    && is_credential_rejection(&error) =>
            {
                *endpoint_refusals = 0;
                return Outcome::Disconnected {
                    reason: "permit_expired",
                    reason_code: 401,
                    bytes: 0,
                    limit: 0,
                    stable: false,
                };
            }
            Err(error) if is_terminal_handshake(&error) => return Outcome::Terminal(error),
            Err(error) => {
                *endpoint_refusals = 0;
                return disconnected_from(&error, false);
            }
        };
        let connected_at = tokio::time::Instant::now();
        let mut saw_healthy = false;
        *generation = generation.saturating_add(1);
        on_state(WsConnectionEvent::Connected {
            generation: *generation,
        });
        let (out_tx, mut out_rx) = mpsc::channel::<Frame>(64);
        if let Some(slot) = publisher {
            slot.set(Arc::new(QueryPublisher {
                outbound: out_tx.clone(),
                query_channel: self.query_channel(),
                frame_bytes: u64::from(self.settings.budget.packet_bytes)
                    .min(MAX_FRAME_BYTES as u64),
            }));
        }
        self.request_slot.set(RequestHandle {
            outbound: out_tx.clone(),
            generation: *generation,
            frame_bytes: u64::from(self.settings.budget.packet_bytes).min(MAX_FRAME_BYTES as u64),
        });
        let (mut sink, mut stream) = socket.split();
        // Seed Hub presence from the 101 upgrade header BEFORE publishing
        // `Subscribed` so an already-offline Hub projects `Connecting -> Offline`
        // directly without flashing a transient `Connected` state. Older Access
        // nodes omit the header and fall back to the sequenced presence frame.
        if let Some(online) = initial_host_online {
            on_state(WsConnectionEvent::HostPresence { online });
        }
        // Access auto-subscribes all fixed inbound device channels during the
        // `?host_id=<id>` HTTP upgrade, so the connection is usable immediately
        // with zero post-upgrade handshake frames.
        self.diagnostics.record(DiagnosticKind::WsSubscribed);
        on_state(WsConnectionEvent::Subscribed {
            generation: *generation,
        });
        let mut ping = tokio::time::interval_at(
            tokio::time::Instant::now() + self.settings.ping_interval,
            self.settings.ping_interval,
        );
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let idle_timeout = idle_timeout(self.settings.ping_interval);
        // Ping cadence, read deadline and idle budget all scale together: at the
        // default 15 s ping this is a 45 s read deadline and a 45 s idle budget.
        // The deadline is three intervals so a single lost pong (a two-interval
        // gap) can never disconnect a healthy channel.
        let read_timeout = read_timeout(self.settings.ping_interval);
        let mut read_deadline = tokio::time::Instant::now() + read_timeout;
        let mut last_activity = tokio::time::Instant::now();
        let now_secs = crate::util::now_unix_ms() as u64 / 1_000;
        let permit_expiry = self.permit_expiry();
        // Send REAUTH no later than half the permit TTL while an async renewal
        // starts with one third left. The callback is never polled from here.
        let reauth_cadence = match (self.settings.reauth_interval, permit_expiry) {
            (Some(configured), Some(expires)) => {
                let half_ttl = (expires.saturating_sub(now_secs) / 2).max(1);
                Some(configured.min(Duration::from_secs(half_ttl)))
            }
            (configured, _) => configured,
        };
        let mut reauth = reauth_cadence.map(|interval| {
            let mut timer =
                tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            timer
        });
        let mut renew_at = permit_expiry
            .filter(|_| self.permit_refresh.is_some())
            .map(|expires| tokio::time::Instant::now() + permit_renew_delay(expires, now_secs));
        let (permit_updates_tx, mut permit_updates_rx) = mpsc::channel::<PermitRefresh>(2);
        let mut renewal_in_flight = false;
        let current_generation = *generation;
        let has_recycle = self.recycle.is_some();
        let mut recycle_wait = self.recycle.clone();
        let mut connectivity_wait = self.connectivity_wake.clone();
        if let Some(wake) = connectivity_wait.as_mut() {
            let _ = wake.borrow_and_update();
        }
        loop {
            if should_stop() {
                let _ = write_message(
                    &mut sink,
                    WsMessage::Close(Some(CloseFrame {
                        code: CloseCode::Normal,
                        reason: "closed".into(),
                    })),
                    WRITE_TIMEOUT,
                )
                .await;
                let _ = sink.close().await;
                return Outcome::Stopped;
            }
            let reauth_due = async {
                match reauth.as_mut() {
                    Some(timer) => {
                        timer.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            let renewal_due = async {
                match renew_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let recycle_due = async {
                match recycle_wait.as_mut() {
                    Some(receiver) => {
                        match receiver
                            .wait_for(|request| request.generation >= current_generation)
                            .await
                        {
                            Ok(request) => request.reason,
                            Err(_) => "reply_timeout",
                        }
                    }
                    None => std::future::pending::<&'static str>().await,
                }
            };
            tokio::select! {
                reason = recycle_due, if has_recycle => {
                    return Outcome::Disconnected {
                        reason,
                        reason_code: -1,
                        bytes: 0,
                        limit: 0,
                        stable: session_is_stable(connected_at, saw_healthy),
                    };
                }
                incoming = stream.next() => {
                    let Some(incoming) = incoming else {
                        return disconnected_from(
                            &AccessError::transport("WebSocket closed"),
                            session_is_stable(connected_at, saw_healthy),
                        );
                    };
                    let message = match incoming {
                        Ok(message) => message,
                        Err(error) => {
                            return disconnected_from(
                                &ws_error(&error),
                                session_is_stable(connected_at, saw_healthy),
                            )
                        }
                    };
                    match message {
                        WsMessage::Binary(bytes) => {
                            last_activity = tokio::time::Instant::now();
                            read_deadline = last_activity + read_timeout;
                            let frame = match Frame::decode(&bytes) {
                                Ok(frame) => frame,
                                Err(_) => {
                                    // A frame type or flag this build does not
                                    // know is forward-compatible, not a contract
                                    // failure: ACK a reliable frame so Access
                                    // releases it, then drop only this frame.
                                    if let Some((message_id, reliable)) =
                                        ack_target_for_undecodable(&bytes)
                                    {
                                        if reliable
                                            && self
                                                .send_frame(&mut sink, ack_for(message_id))
                                                .await
                                                .is_err()
                                        {
                                            return disconnected_from(
                                                &AccessError::transport("WebSocket ack failed"),
                                                session_is_stable(connected_at, saw_healthy),
                                            );
                                        }
                                    }
                                    continue;
                                }
                            };
                            if frame.kind == Some(FrameType::Ack) && frame.error_code == 0 {
                                saw_healthy = true;
                            }
                            // Hub presence is a raw one-byte side channel, not a
                            // sealed envelope: it belongs to no session and must
                            // never reach the event, notice or reply lanes.
                            if frame.kind == Some(FrameType::Deliver)
                                && frame.channel == self.presence_channel()
                            {
                                if let Err(error) = self
                                    .handle_presence_frame(&frame, &mut sink, on_state)
                                    .await
                                {
                                    return disconnected_from(
                                        &error,
                                        session_is_stable(connected_at, saw_healthy),
                                    );
                                }
                                continue;
                            }
                            match self.handle_frame(
                                frame,
                                *generation,
                                on_event,
                                on_live,
                                on_notice,
                                on_reply,
                                &mut sink,
                            ).await {
                                FrameOutcome::Continue => {}
                                FrameOutcome::Stop => {
                                    let _ = sink.close().await;
                                    return Outcome::Stopped;
                                }
                                FrameOutcome::Terminal(error) => return Outcome::Terminal(error),
                                FrameOutcome::Disconnected(error) => {
                                    return disconnected_from(
                                        &error,
                                        session_is_stable(connected_at, saw_healthy),
                                    )
                                }
                            }
                        }
                        WsMessage::Ping(payload) => {
                            last_activity = tokio::time::Instant::now();
                            read_deadline = last_activity + read_timeout;
                            if write_message(&mut sink, WsMessage::Pong(payload), WRITE_TIMEOUT).await.is_err() {
                                return disconnected_from(
                                    &AccessError::transport("WebSocket pong failed"),
                                    session_is_stable(connected_at, saw_healthy),
                                );
                            }
                        }
                        WsMessage::Pong(_) => {
                            last_activity = tokio::time::Instant::now();
                            read_deadline = last_activity + read_timeout;
                            saw_healthy = true;
                        }
                        WsMessage::Close(frame) => {
                            return close_outcome(
                                frame,
                                session_is_stable(connected_at, saw_healthy),
                            );
                        }
                        _ => {}
                    }
                }
                _ = tokio::time::sleep_until(read_deadline) => {
                    // No inbound frame for the full read budget: the channel is
                    // half-open. This is separate from the idle check inside
                    // the ping tick so a peer that stops reading never keeps a
                    // dead lane alive just because writes still succeed.
                    return disconnected_from(
                        &AccessError::transport("WebSocket read timed out"),
                        session_is_stable(connected_at, saw_healthy),
                    );
                }
                outbound = out_rx.recv() => {
                    if let Some(frame) = outbound {
                        if self.send_frame(&mut sink, frame).await.is_err() {
                            return disconnected_from(
                                &AccessError::transport("WebSocket publish failed"),
                                session_is_stable(connected_at, saw_healthy),
                            );
                        }
                    }
                }
                _ = ping.tick() => {
                    if last_activity.elapsed() >= idle_timeout {
                        return disconnected_from(
                            &AccessError::transport("WebSocket keepalive timed out"),
                            session_is_stable(connected_at, saw_healthy),
                        );
                    }
                    if write_message(&mut sink, WsMessage::Ping(Vec::new().into()), WRITE_TIMEOUT).await.is_err() {
                        return disconnected_from(
                                &AccessError::transport("WebSocket ping failed"),
                                session_is_stable(connected_at, saw_healthy),
                            );
                    }
                }
                connectivity_changed = async {
                    match connectivity_wait.as_mut() {
                        Some(wake) => wake.changed().await.is_ok(),
                        None => std::future::pending::<bool>().await,
                    }
                } => {
                    if !connectivity_changed {
                        connectivity_wait = None;
                        continue;
                    }
                    // A platform network change (e.g. Wi-Fi <-> 5G) may leave
                    // the existing TCP socket half-open. Send one immediate
                    // ping and bound the pong deadline so a dead socket
                    // reconnects in seconds while a healthy socket stays up.
                    if write_message(&mut sink, WsMessage::Ping(Vec::new().into()), WRITE_TIMEOUT).await.is_err() {
                        return disconnected_from(
                            &AccessError::transport("WebSocket connectivity probe failed"),
                            session_is_stable(connected_at, saw_healthy),
                        );
                    }
                    let probe_deadline =
                        tokio::time::Instant::now() + CONNECTIVITY_PROBE_TIMEOUT.min(read_timeout);
                    if probe_deadline < read_deadline {
                        read_deadline = probe_deadline;
                    }
                }
                _ = renewal_due, if renew_at.is_some() && !renewal_in_flight => {
                    let Some(refresh) = self.permit_refresh.clone() else {
                        renew_at = None;
                        continue;
                    };
                    // The renewal path performs SecretStore and Cloud I/O in a
                    // separate task, never on this read loop.
                    renewal_in_flight = true;
                    renew_at = Some(tokio::time::Instant::now() + PERMIT_RENEW_RETRY);
                    let updates = permit_updates_tx.clone();
                    tokio::spawn(async move {
                        let outcome =
                            match tokio::time::timeout(PERMIT_RENEW_TIMEOUT, refresh()).await {
                                Ok(outcome) => outcome,
                                Err(_) => PermitRefresh::Pending,
                            };
                        let _ = updates.send(outcome).await;
                    });
                }
                update = permit_updates_rx.recv(), if renewal_in_flight => {
                    renewal_in_flight = false;
                    match update {
                        Some(PermitRefresh::Fresh { token, expires_at }) => {
                            self.set_permit_expiry(expires_at);
                            let changed = !token.is_empty() && token != self.current_token();
                            if changed {
                                self.replace_token(token.clone());
                                if self.send_reauth(&mut sink, &token).await.is_err() {
                                    return disconnected_from(
                                        &AccessError::transport("WebSocket reauth failed"),
                                        session_is_stable(connected_at, saw_healthy),
                                    );
                                }
                            }
                            // An unchanged permit means the shared policy has
                            // not minted yet: keep the bounded retry cadence.
                            // A new permit arms the next TTL/3 schedule.
                            renew_at = Some(
                                tokio::time::Instant::now()
                                    + if changed {
                                        let now = crate::util::now_unix_ms() as u64 / 1_000;
                                        permit_renew_delay(expires_at, now)
                                    } else {
                                        PERMIT_RENEW_RETRY
                                    },
                            );
                        }
                        Some(PermitRefresh::Rejected) => {
                            return Outcome::Terminal(AccessError {
                                code: Some(whalerein_proto::ErrorCode::Unauthorized),
                                ..AccessError::protocol(
                                    "the Cloud session can no longer mint a permit",
                                )
                            })
                        }
                        Some(PermitRefresh::Pending) | None => {
                            // The shared policy has not minted yet; keep the
                            // bounded retry cadence while the connection lives.
                            renew_at =
                                Some(tokio::time::Instant::now() + PERMIT_RENEW_RETRY);
                        }
                    }
                }
                _ = reauth_due => {
                    if self.permit_refresh.is_none() {
                        continue;
                    }
                    let token = self.current_token();
                    if token.is_empty() {
                        continue;
                    }
                    if self.send_reauth(&mut sink, &token).await.is_err() {
                        return disconnected_from(
                            &AccessError::transport("WebSocket reauth failed"),
                            session_is_stable(connected_at, saw_healthy),
                        );
                    }
                }
            }
        }
    }

    /// Handle one inbound `presence/{host_id}` frame.
    ///
    /// Access pushes a one-byte snapshot on registration and a reliable
    /// transition on every presence change. The body is not a sealed envelope,
    /// so it is interpreted here and never handed to the delivery lanes.
    ///
    /// A body this build does not accept is forward-compatible noise, not a
    /// contract failure: the frame is dropped and the session lives on. A
    /// reliable frame is always acknowledged first, because Access tracks a
    /// pending slot per reliable delivery and an unacked presence frame leaks
    /// that slot.
    async fn handle_presence_frame<G>(
        &self,
        frame: &Frame,
        sink: &mut Sink,
        on_state: &mut G,
    ) -> Result<(), AccessError>
    where
        G: FnMut(WsConnectionEvent),
    {
        let online = match frame.body.as_slice() {
            [0] => Some(false),
            [1] => Some(true),
            _ => None,
        };
        if frame.flags & FLAG_RELIABLE != 0 {
            self.send_frame(sink, ack_for(frame.message_id)).await?;
        }
        if let Some(online) = online {
            on_state(WsConnectionEvent::HostPresence { online });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_frame<E, L, N, R>(
        &self,
        frame: Frame,
        generation: u64,
        on_event: &mut E,
        on_live: &mut L,
        on_notice: &mut N,
        on_reply: &mut R,
        sink: &mut Sink,
    ) -> FrameOutcome
    where
        E: FnMut(&EventEnvelope) -> bool,
        L: FnMut(&EventEnvelope) -> bool,
        N: FnMut(&RequestStateNotice) -> bool,
        R: FnMut(QueryReply) -> bool,
    {
        match frame.kind {
            Some(FrameType::Deliver) => {
                let reliable = frame.flags & FLAG_RELIABLE != 0;
                let keep = if frame.channel == self.event_channel() {
                    match EventEnvelope::decode(frame.body.as_slice()) {
                        Ok(envelope) => {
                            if let Err(error) = transport::validate_event_representation(&envelope)
                            {
                                return FrameOutcome::Terminal(event_representation_error(
                                    error,
                                    "incoming event does not advertise relay epoch 6",
                                ));
                            }
                            on_event(&envelope)
                        }
                        Err(_) => return self.drop_frame(&frame, sink).await,
                    }
                } else if frame.channel == self.live_channel() {
                    match EventEnvelope::decode(frame.body.as_slice()) {
                        Ok(envelope) => {
                            if let Err(error) =
                                transport::validate_live_event_representation(&envelope)
                            {
                                return FrameOutcome::Terminal(event_representation_error(
                                    error,
                                    "incoming live event does not advertise relay epoch 6",
                                ));
                            }
                            on_live(&envelope)
                        }
                        Err(_) => return self.drop_frame(&frame, sink).await,
                    }
                } else if frame.channel == self.notice_channel() {
                    match RequestStateNotice::decode(frame.body.as_slice()) {
                        Ok(notice) => {
                            if transport::require_relay_epoch(notice.relay_version).is_err() {
                                return FrameOutcome::Terminal(transport::protocol_incompatible(
                                    "incoming result notice does not advertise relay epoch 6",
                                ));
                            }
                            if notice.request_id.is_empty() {
                                return self.drop_frame(&frame, sink).await;
                            }
                            on_notice(&notice)
                        }
                        Err(_) => return self.drop_frame(&frame, sink).await,
                    }
                } else if frame.channel == self.reply_channel() {
                    let result = match HostResult::decode(frame.body.as_slice()) {
                        Ok(result) => result,
                        Err(_) => return self.drop_frame(&frame, sink).await,
                    };
                    if let Err(error) = transport::validate_host_result_representation(&result) {
                        return FrameOutcome::Terminal(error);
                    }
                    // The correlation must be the request identity. A reply
                    // that fails this is a protocol defect, not a near-miss
                    // for a different request.
                    if frame.correlation.is_empty()
                        || frame.correlation != result.request_id.as_bytes()
                    {
                        return self.drop_frame(&frame, sink).await;
                    }
                    if frame.deadline_unix_ms != 0
                        && frame.deadline_unix_ms <= crate::util::now_unix_ms() as u64
                    {
                        // An already expired delivery can never complete a
                        // waiter, but a reliable delivery must still be ACKed
                        // so Access releases its pending slot.
                        true
                    } else {
                        let reply = QueryReply {
                            result,
                            connection_generation: generation,
                        };
                        on_reply(reply)
                    }
                } else if frame.channel == self.receipt_channel() {
                    if frame.error_code != 0 {
                        let Ok(request_id) = std::str::from_utf8(frame.correlation.as_slice())
                        else {
                            return self.drop_frame(&frame, sink).await;
                        };
                        if request_id.is_empty() {
                            return self.drop_frame(&frame, sink).await;
                        }
                        let reply =
                            status_reply_with(frame.error_code, frame.reason, frame.retry_after_ms)
                                .unwrap_or(RequestLaneReply::Failure {
                                    terminal: true,
                                    status: u16::try_from(frame.error_code).ok(),
                                    detail: "Access reported a request receipt status",
                                    hint: LaneHint::default(),
                                });
                        self.requests
                            .dispatch(generation, RequestLane::Receipt, request_id, reply);
                        true
                    } else {
                        let receipt = match RequestReceipt::decode(frame.body.as_slice()) {
                            Ok(receipt) => receipt,
                            Err(_) => return self.drop_frame(&frame, sink).await,
                        };
                        if frame.correlation.is_empty()
                            || frame.correlation != receipt.request_id.as_bytes()
                        {
                            return self.drop_frame(&frame, sink).await;
                        }
                        let request_id = receipt.request_id.clone();
                        self.requests.dispatch(
                            generation,
                            RequestLane::Receipt,
                            &request_id,
                            RequestLaneReply::Receipt(receipt),
                        );
                        true
                    }
                } else if frame.channel == self.state_channel() {
                    if frame.error_code != 0 {
                        let Ok(request_id) = std::str::from_utf8(frame.correlation.as_slice())
                        else {
                            return self.drop_frame(&frame, sink).await;
                        };
                        if request_id.is_empty() {
                            return self.drop_frame(&frame, sink).await;
                        }
                        let reply =
                            status_reply_with(frame.error_code, frame.reason, frame.retry_after_ms)
                                .unwrap_or(RequestLaneReply::Failure {
                                    terminal: true,
                                    status: u16::try_from(frame.error_code).ok(),
                                    detail: "Access reported a request state status",
                                    hint: LaneHint::default(),
                                });
                        self.requests
                            .dispatch(generation, RequestLane::State, request_id, reply);
                        true
                    } else {
                        let state = match RequestState::decode(frame.body.as_slice()) {
                            Ok(state) => state,
                            Err(_) => return self.drop_frame(&frame, sink).await,
                        };
                        if frame.correlation.is_empty()
                            || frame.correlation != state.request_id.as_bytes()
                        {
                            return self.drop_frame(&frame, sink).await;
                        }
                        let request_id = state.request_id.clone();
                        self.requests.dispatch(
                            generation,
                            RequestLane::State,
                            &request_id,
                            RequestLaneReply::State(state),
                        );
                        true
                    }
                } else if frame.channel == self.heartbeat_ack_channel() {
                    let Ok(request_id) = std::str::from_utf8(frame.correlation.as_slice()) else {
                        return self.drop_frame(&frame, sink).await;
                    };
                    if request_id.is_empty() {
                        return self.drop_frame(&frame, sink).await;
                    }
                    let reply = match status_reply_with(
                        frame.error_code,
                        frame.reason,
                        frame.retry_after_ms,
                    ) {
                        Some(failure) => failure,
                        None => RequestLaneReply::HeartbeatAck,
                    };
                    self.requests.dispatch(
                        generation,
                        RequestLane::HeartbeatAck,
                        request_id,
                        reply,
                    );
                    true
                } else {
                    // A frame on a foreign channel is an Access defect, never
                    // a message for this receiver; it is not printed or read.
                    true
                };
                if reliable {
                    let ack = Frame {
                        kind: Some(FrameType::Ack),
                        message_id: frame.message_id,
                        ..Frame::default()
                    };
                    if self.send_frame(sink, ack).await.is_err() {
                        return FrameOutcome::Disconnected(AccessError::transport(
                            "WebSocket ack failed",
                        ));
                    }
                }
                if keep {
                    FrameOutcome::Continue
                } else {
                    FrameOutcome::Stop
                }
            }
            Some(FrameType::Ack) if frame.error_code != 0 => {
                if let Ok(request_id) = String::from_utf8(frame.correlation) {
                    if !request_id.is_empty() {
                        let error = match frame.error_code {
                            1 => AccessError {
                                code: Some(whalerein_proto::ErrorCode::Forbidden),
                                ..AccessError::protocol("Access refused the WebSocket publish")
                            },
                            _ => AccessError::protocol(format!(
                                "Access rejected WebSocket publish with code {}",
                                frame.error_code
                            )),
                        };
                        self.requests.fail_request(generation, &request_id, error);
                    }
                }
                FrameOutcome::Continue
            }
            _ => FrameOutcome::Continue,
        }
    }

    async fn send_frame(&self, sink: &mut Sink, frame: Frame) -> Result<(), AccessError> {
        let encoded = frame.encode()?;
        write_message(sink, WsMessage::Binary(encoded.into()), WRITE_TIMEOUT).await
    }

    /// Drop one delivery frame without killing the session. A reliable frame is
    /// acknowledged first so Access never waits out its pending-slot timeout for
    /// a frame this client chose to ignore.
    async fn drop_frame(&self, frame: &Frame, sink: &mut Sink) -> FrameOutcome {
        if frame.flags & FLAG_RELIABLE != 0 {
            if let Err(error) = self.send_frame(sink, ack_for(frame.message_id)).await {
                return FrameOutcome::Disconnected(error);
            }
        }
        FrameOutcome::Continue
    }

    fn authenticated_request(
        &self,
        token: &str,
    ) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, AccessError> {
        if token.is_empty() {
            return Err(AccessError {
                code: Some(whalerein_proto::ErrorCode::Unauthorized),
                ..AccessError::protocol("the Device credential is missing")
            });
        }
        let mut endpoint = self.settings.endpoint.clone();
        endpoint
            .query_pairs_mut()
            .append_pair("host_id", &self.host_id);
        let mut request = endpoint
            .as_str()
            .into_client_request()
            .map_err(|_| AccessError::protocol("invalid WebSocket endpoint"))?;
        let authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| AccessError::protocol("invalid Device credential"))?;
        request.headers_mut().insert("authorization", authorization);
        request.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_static(WS_SUBPROTOCOL),
        );
        Ok(request)
    }

    async fn connect(
        &self,
        request: tokio_tungstenite::tungstenite::http::Request<()>,
    ) -> Result<
        (
            WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
            Option<bool>,
        ),
        AccessError,
    > {
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        // Bound the whole upgrade so a hung TCP connect or TLS handshake turns
        // into a retryable error instead of an indefinitely pending future.
        let handshake = async {
            if self.settings.secure() {
                let tls = self
                    .tls
                    .get_or_try_init(|| async { self.settings.client_config() })
                    .await?
                    .clone();
                let connector = Connector::Rustls(tls);
                let (socket, response) =
                    connect_async_tls_with_config(request, Some(config), true, Some(connector))
                        .await
                        .map_err(|error| handshake_error(&error))?;
                verify_subprotocol(&response)?;
                Ok((socket, parse_host_online_header(&response)))
            } else {
                let (socket, response) = connect_async_with_config(request, Some(config), true)
                    .await
                    .map_err(|error| handshake_error(&error))?;
                verify_subprotocol(&response)?;
                Ok((socket, parse_host_online_header(&response)))
            }
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, handshake).await {
            Ok(result) => result,
            Err(_) => Err(AccessError::wait_timeout("WebSocket connect timed out")),
        }
    }
}

fn parse_host_online_header<T>(
    response: &tokio_tungstenite::tungstenite::http::Response<T>,
) -> Option<bool> {
    match response
        .headers()
        .get(HOST_ONLINE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
    {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    }
}

/// Map an Access reply status to the client error taxonomy: retryable statuses
/// stay transport errors, every other status is terminal for that request.
///
/// A `503` that names `quota_exhausted` is the one retryable status that is
/// not a transport error. It is a cost-control block, not an outage: callers
/// must not retry it immediately, and it never reads as lost authority.
fn reply_failure(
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
fn status_reply(error_code: u32) -> Option<RequestLaneReply> {
    status_reply_with(error_code, 0, 0)
}

/// Like `status_reply`, keeping the optional reason and retry hint.
fn status_reply_with(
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

/// Bounded socket write. A peer that stops reading must not freeze the read
/// loop, pings, reauth or RPC waiters indefinitely; callers treat the error as
/// a disconnect and reconnect.
async fn write_message<S>(
    sink: &mut S,
    message: WsMessage,
    timeout: Duration,
) -> Result<(), AccessError>
where
    S: futures_util::Sink<WsMessage> + Unpin,
{
    match tokio::time::timeout(timeout, sink.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(AccessError::transport("WebSocket write failed")),
        Err(_) => Err(AccessError::wait_timeout("WebSocket write timed out")),
    }
}

type Sink = futures_util::stream::SplitSink<
    WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    WsMessage,
>;

enum Outcome {
    Stopped,
    Disconnected {
        reason: &'static str,
        reason_code: i32,
        bytes: u64,
        limit: u64,
        /// The session lived past the stability threshold, or proved healthy
        /// after the minimum window, so the reconnect attempt may reset.
        stable: bool,
    },
    Terminal(AccessError),
}

enum FrameOutcome {
    Continue,
    Stop,
    Disconnected(AccessError),
    Terminal(AccessError),
}

/// A session earns a backoff reset only after staying connected, optionally
/// accelerated by a healthy post-handshake pong or reliable ACK.
fn session_is_stable(connected_at: tokio::time::Instant, healthy: bool) -> bool {
    let elapsed = connected_at.elapsed();
    elapsed >= STABLE_CONNECTION || (healthy && elapsed >= STABLE_HEALTHY_MIN)
}

/// One bare acknowledgement for a received delivery.
fn ack_for(message_id: u64) -> Frame {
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
fn ack_target_for_undecodable(bytes: &[u8]) -> Option<(u64, bool)> {
    let wire = <whalerein_proto::WsFrame as prost::Message>::decode(bytes).ok()?;
    Some((wire.message_id, wire.flags & u32::from(FLAG_RELIABLE) != 0))
}

fn event_representation_error(error: AccessError, detail: &'static str) -> AccessError {
    if error.code == Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible) {
        transport::protocol_incompatible(detail)
    } else {
        AccessError::protocol("invalid WebSocket event envelope")
    }
}

/// An HTTP 401/403 during the handshake rejects the Device credential.
fn is_credential_rejection(error: &AccessError) -> bool {
    error.code == Some(whalerein_proto::ErrorCode::Unauthorized)
}

/// A handshake failure this client must not retry forever: the credential was
/// rejected, or the peer did not negotiate the one protocol version this build
/// speaks. Transport failures stay retryable.
fn is_terminal_handshake(error: &AccessError) -> bool {
    is_credential_rejection(error)
        || error.code == Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible)
}

/// An upgrade refused because the endpoint is absent: an Access node too old to
/// serve `/v1/ws`, or an ingress in front of one during a rolling deploy.
fn is_endpoint_refusal(error: &AccessError) -> bool {
    matches!(error.status, Some(404 | 405 | 426))
}

/// Promote a repeated endpoint refusal into the terminal protocol upgrade
/// error. The message stays actionable for the user instead of surfacing a
/// bare handshake failure.
fn endpoint_incompatible(error: &AccessError) -> AccessError {
    AccessError {
        status: error.status,
        code: Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
        ..AccessError::protocol("Access does not serve this WebSocket endpoint; upgrade Access")
    }
}

/// The server must echo the single accepted subprotocol. A missing or different
/// value means this is not a `whalerein.v1` Access endpoint.
fn verify_subprotocol<B>(
    response: &tokio_tungstenite::tungstenite::http::Response<B>,
) -> Result<(), AccessError> {
    let echoed = response
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|value| value.to_str().ok());
    if echoed == Some(WS_SUBPROTOCOL) {
        Ok(())
    } else {
        Err(AccessError {
            code: Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
            ..AccessError::protocol(
                "Access did not negotiate the whalerein.v1 WebSocket subprotocol",
            )
        })
    }
}

fn handshake_error(error: &tokio_tungstenite::tungstenite::Error) -> AccessError {
    use tokio_tungstenite::tungstenite::Error;
    // TLS trust and platform local-network denial are decided from the error
    // chain before the WebSocket-specific mapping, so a self-signed or
    // permission-denied failure stays distinguishable from an outage.
    if super::http::is_certificate_rejection(error) {
        return AccessError::tls_untrusted();
    }
    if super::http::is_network_denial(error) {
        return AccessError::network_denied();
    }
    match error {
        Error::Http(response) => match response.status().as_u16() {
            status @ (401 | 403) => AccessError {
                status: Some(status),
                code: Some(whalerein_proto::ErrorCode::Unauthorized),
                ..AccessError::protocol("Access rejected the Device credential")
            },
            // The endpoint is absent rather than incompatible: an old Access
            // node or an ingress may briefly refuse the upgrade during a
            // rolling deploy. Stay retryable; the run loop promotes repeated
            // refusals into the terminal protocol upgrade error.
            status @ (404 | 405 | 426) => AccessError {
                status: Some(status),
                ..AccessError::transport("Access refused the WebSocket upgrade")
            },
            status => AccessError {
                status: Some(status),
                ..AccessError::transport("WebSocket handshake refused")
            },
        },
        Error::Io(_) => AccessError::transport("WebSocket connection failed"),
        _ => AccessError::transport("WebSocket handshake failed"),
    }
}

fn ws_error(error: &tokio_tungstenite::tungstenite::Error) -> AccessError {
    handshake_error(error)
}

fn close_outcome(frame: Option<CloseFrame>, stable: bool) -> Outcome {
    match frame.map(|frame| frame.code) {
        Some(CloseCode::Library(4403)) => Outcome::Terminal(AccessError {
            reason: "session_revoked".to_owned(),
            code: Some(whalerein_proto::ErrorCode::Unauthorized),
            ..AccessError::protocol("Access revoked the Device session")
        }),
        Some(CloseCode::Library(4401)) | Some(CloseCode::Library(4402)) => Outcome::Disconnected {
            reason: "permit_expired",
            reason_code: 0,
            bytes: 0,
            limit: 0,
            stable,
        },
        Some(CloseCode::Library(4408)) => Outcome::Disconnected {
            reason: "slow_consumer",
            reason_code: 0,
            bytes: 0,
            limit: 0,
            stable,
        },
        // Access closes a connection affected by an active workspace quota
        // block with 4410. The pairing and grants stay valid, so the client
        // backs off and reconnects after the quota reset instead of treating
        // the disconnect as a revocation.
        Some(CloseCode::Library(4410)) => Outcome::Disconnected {
            reason: "quota_exhausted",
            reason_code: 0,
            bytes: 0,
            limit: 0,
            stable,
        },
        Some(_) => Outcome::Disconnected {
            reason: "server_disconnect",
            reason_code: 0,
            bytes: 0,
            limit: 0,
            stable,
        },
        None => Outcome::Disconnected {
            reason: "transport_closed",
            reason_code: -1,
            bytes: 0,
            limit: 0,
            stable,
        },
    }
}

fn disconnected_from(error: &AccessError, stable: bool) -> Outcome {
    let (reason, reason_code) = match error.kind {
        super::AccessErrorKind::Timeout | super::AccessErrorKind::WaitTimeout => ("timeout", -1),
        super::AccessErrorKind::Transport => ("io_error", -1),
        super::AccessErrorKind::TlsUntrusted => ("tls_untrusted", -1),
        super::AccessErrorKind::NetworkDenied => ("local_network_denied", -1),
        _ => ("transport_closed", -1),
    };
    Outcome::Disconnected {
        reason,
        reason_code,
        bytes: 0,
        limit: 0,
        stable,
    }
}

/// Exponential, capped, jittered reconnect delay.
pub fn backoff_delay(attempt: u32, jitter_fraction: f64) -> Duration {
    let exponent = attempt.min(16);
    let base = BACKOFF_BASE
        .saturating_mul(1u32.checked_shl(exponent).unwrap_or(u32::MAX))
        .min(BACKOFF_CAP);
    let jitter = jitter_fraction.clamp(0.0, 1.0) * 0.25;
    let factor = 1.0 - jitter;
    Duration::from_secs_f64(base.as_secs_f64() * factor)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_settings_reject_zero_port_urls() {
        assert!(WsSettings::parse("wss://access.example.test:0/v1/ws").is_err());
        assert!(WsSettings::from_access_url("https://access.example.test:0").is_err());
        assert!(WsSettings::parse("wss://access.example.test/v1/ws").is_ok());
        assert!(WsSettings::from_access_url("https://access.example.test").is_ok());
    }

    #[test]
    fn liveness_budgets_only_fire_on_a_half_open_channel() {
        // The tightened cadence: a ping every 15 s and a 45 s read budget.
        assert_eq!(DEFAULT_PING_INTERVAL, Duration::from_secs(15));
        assert_eq!(read_timeout(DEFAULT_PING_INTERVAL), Duration::from_secs(45));
        // Both budgets derive from the cadence so a custom interval stays
        // coherent. The read deadline is three intervals: strictly greater than
        // the two-interval gap one lost pong creates, so a single missed pong
        // can never end a healthy channel.
        assert_eq!(idle_timeout(DEFAULT_PING_INTERVAL), Duration::from_secs(45));
        for interval in [
            DEFAULT_PING_INTERVAL,
            Duration::from_millis(100),
            Duration::from_secs(5),
        ] {
            assert_eq!(read_timeout(interval), idle_timeout(interval));
            assert!(read_timeout(interval) > interval * 2);
        }
        // The settings constructors default to the tightened cadence.
        let settings = WsSettings::parse("wss://access.example.test/v1/ws").expect("settings");
        assert_eq!(settings.ping_interval, DEFAULT_PING_INTERVAL);
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn one_missed_pong_keeps_the_channel_and_a_dead_peer_is_dropped() {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |_request: &Request, mut response: Response| {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            WS_SUBPROTOCOL,
                        ),
                    );
                    Ok::<Response, ErrorResponse>(response)
                },
            )
            .await
            .expect("handshake");
            let started = tokio::time::Instant::now();
            let mut pings = 0_u32;
            while let Some(message) = ws.next().await {
                let Ok(WsMessage::Ping(payload)) = message else {
                    continue;
                };
                pings += 1;
                // Answer only every second ping while the channel is healthy, so
                // each inbound gap is two ping intervals (one lost pong). A
                // 2 x ping deadline would fire at that gap; the 3 x ping deadline
                // must ride it out.
                if pings.is_multiple_of(2) && started.elapsed() < Duration::from_millis(500) {
                    ws.send(WsMessage::Pong(payload)).await.expect("pong");
                }
                // After that the peer is dead and answers nothing.
                if started.elapsed() >= Duration::from_millis(500) {
                    return;
                }
            }
        });

        let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
        settings.ping_interval = Duration::from_millis(100);
        let client =
            DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_run = Arc::clone(&stop);
        let (states, mut disconnected) = tokio::sync::mpsc::unbounded_channel();
        let runner = tokio::spawn(async move {
            client
                .run(
                    move || stop_for_run.load(Ordering::SeqCst),
                    |_| true,
                    |_| true,
                    |_| true,
                    |_| true,
                    move |event| {
                        if event == WsConnectionEvent::Disconnected {
                            let _ = states.send(());
                        }
                    },
                    None,
                )
                .await
        });

        // Healthy phase: at 100 ms pings a single missed pong leaves a 200 ms
        // gap, which must not end the channel.
        let healthy_until = tokio::time::Instant::now() + Duration::from_millis(450);
        while tokio::time::Instant::now() < healthy_until {
            if tokio::time::timeout(Duration::from_millis(50), disconnected.recv())
                .await
                .is_ok()
            {
                panic!("a single missed pong must not end a healthy channel");
            }
        }
        // Dead peer: silence for three intervals drops the channel.
        tokio::time::timeout(Duration::from_secs(3), disconnected.recv())
            .await
            .expect("a peer that stops answering must be dropped")
            .expect("disconnect notice");
        stop.store(true, Ordering::SeqCst);
        let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
        let _ = server.await;
    }

    #[test]
    fn ws_settings_reject_hostless_and_backslash_authorities() {
        for value in [
            "ws:///relay.example.test/v1/ws",
            "wss:///relay.example.test",
            "ws://\\relay.example.test/v1/ws",
            "ws://\\@evil.example/v1/ws",
            "wss://relay.example.test\\path",
            "wss://relay.example.test\t/v1/ws",
        ] {
            assert!(
                WsSettings::parse(value).is_err(),
                "accepted ambiguous WebSocket endpoint {value:?}"
            );
        }
        for value in [
            "https:///access.example.test",
            "https://\\access.example.test",
            "https://\\@evil.example",
            "https://access.example.test\\path",
            "https://access.example.test\t",
        ] {
            assert!(
                WsSettings::from_access_url(value).is_err(),
                "accepted ambiguous Access URL {value:?}"
            );
        }
        assert!(WsSettings::parse("wss://relay.example.test").is_ok());
        assert!(WsSettings::parse("ws://127.0.0.1:8443/v1/ws").is_ok());
        // Plaintext WebSocket follows the loopback rule of plain HTTP.
        for value in [
            "ws://relay.example.test:8443/v1/ws",
            "ws://192.168.1.20:8080/v1/ws",
            "http://access.example.test:8080",
        ] {
            assert!(
                WsSettings::parse(value).is_err(),
                "accepted a non-loopback plaintext WebSocket endpoint {value:?}"
            );
        }
        assert!(WsSettings::from_access_url("http://127.0.0.3:8080").is_ok());
    }

    /// A sink that never becomes ready, standing in for a peer that stopped
    /// reading while the socket buffer is full.
    struct StalledSink;

    impl futures_util::Sink<WsMessage> for StalledSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn start_send(self: std::pin::Pin<&mut Self>, _item: WsMessage) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn stalled_peer_write_is_bounded_and_retryable() {
        let mut sink = StalledSink;
        let error = write_message(
            &mut sink,
            WsMessage::Binary(Vec::new().into()),
            Duration::from_millis(25),
        )
        .await
        .expect_err("a stalled peer must not block the write forever");
        assert!(
            error.is_retryable_transport(),
            "a stalled write must stay retryable so the client reconnects"
        );
    }

    #[test]
    fn reply_statuses_split_terminal_from_retryable() {
        assert!(
            !reply_failure(true, Some(403), "terminal", LaneHint::default())
                .is_retryable_transport()
        );
        assert!(
            reply_failure(false, Some(503), "retryable", LaneHint::default())
                .is_retryable_transport()
        );
        assert!(status_reply(0).is_none());
        match status_reply(503) {
            Some(RequestLaneReply::Failure { terminal, .. }) => assert!(!terminal),
            _ => panic!("503 must be a retryable lane failure"),
        }
        for code in [403u32, 404, 409] {
            match status_reply(code) {
                Some(RequestLaneReply::Failure { terminal, .. }) => assert!(terminal),
                _ => panic!("{code} must be a terminal lane failure"),
            }
        }
    }

    fn close(code: u16) -> Option<CloseFrame> {
        Some(CloseFrame {
            code: CloseCode::Library(code),
            reason: "".into(),
        })
    }

    #[test]
    fn close_codes_separate_terminal_revocation_from_retries() {
        assert!(matches!(
            close_outcome(close(4403), true),
            Outcome::Terminal(_)
        ));
        for code in [4401u16, 4402, 4408, 4410, 1006] {
            match close_outcome(close(code), true) {
                Outcome::Disconnected { stable: true, .. } => {}
                _ => panic!("close {code} was terminal or unstable"),
            }
        }
        let permit = close_outcome(close(4401), false);
        match permit {
            Outcome::Disconnected { reason, stable, .. } => {
                assert_eq!(reason, "permit_expired");
                assert!(!stable);
            }
            _ => panic!("permit expiry must be retryable"),
        }
        let slow = close_outcome(close(4408), true);
        match slow {
            Outcome::Disconnected { reason, .. } => assert_eq!(reason, "slow_consumer"),
            _ => panic!("slow consumer must be retryable"),
        }
        let quota = close_outcome(close(4410), true);
        match quota {
            Outcome::Disconnected { reason, .. } => assert_eq!(reason, "quota_exhausted"),
            _ => panic!("quota block must stay retryable and distinct from revocation"),
        }
    }

    #[test]
    fn only_a_session_past_the_stability_threshold_resets_backoff() {
        let now = tokio::time::Instant::now();
        assert!(!session_is_stable(now, false));
        assert!(!session_is_stable(now, true));
        let just_connected = now.checked_sub(Duration::from_secs(2)).expect("instant");
        assert!(
            !session_is_stable(just_connected, true),
            "a healthy signal inside the minimum window must not reset backoff"
        );
        let healthy = now
            .checked_sub(STABLE_HEALTHY_MIN + Duration::from_secs(1))
            .expect("instant");
        assert!(session_is_stable(healthy, true));
        assert!(!session_is_stable(healthy, false));
        let settled = now
            .checked_sub(STABLE_CONNECTION - Duration::from_secs(1))
            .expect("instant");
        assert!(
            !session_is_stable(settled, false),
            "an accept-then-close session must keep escalating"
        );
        let long_lived = now
            .checked_sub(STABLE_CONNECTION + Duration::from_secs(1))
            .expect("instant");
        assert!(session_is_stable(long_lived, false));
    }

    #[tokio::test]
    async fn queries_fail_fast_after_the_connection_closes() {
        let (outbound, receiver) = mpsc::channel(4);
        let publisher = QueryPublisher {
            outbound,
            query_channel: "host/host/device/device/query".to_owned(),
            frame_bytes: 1 << 20,
        };
        drop(receiver);
        let request = HostRequest {
            request_id: "request".to_owned(),
            expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
            ..HostRequest::default()
        };
        // A closed connection drops its receiver, so queued frames are gone and
        // a late publish fails immediately instead of being retained.
        assert!(publisher.publish(&request).await.is_err());
    }

    #[test]
    fn permit_rejections_fail_closed_after_the_cap() {
        assert_eq!(next_permit_rejection(0, true), Some(1));
        assert_eq!(next_permit_rejection(1, true), Some(2));
        assert_eq!(
            next_permit_rejection(2, true),
            None,
            "three consecutive rejections must end the loop"
        );
        assert_eq!(
            next_permit_rejection(0, false),
            None,
            "no fresh permit must fail closed immediately"
        );
    }

    fn test_settings() -> WsSettings {
        WsSettings::parse("wss://access.test/v1/ws").expect("settings")
    }

    #[test]
    fn handshake_binds_host_id_for_server_auto_subscription() {
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host-1",
            "device-1",
            "token",
            Arc::default(),
        );
        let request = client.authenticated_request("token").expect("request");
        assert_eq!(request.uri().path(), "/v1/ws");
        assert_eq!(request.uri().query(), Some("host_id=host-1"));
    }

    #[tokio::test]
    async fn request_waiter_matches_only_its_generation_lane_and_request() {
        let waiters = RequestWaiters::default();
        let (guard, mut receiver) = waiters
            .register(7, "req-1", RequestLane::Receipt)
            .expect("register");
        // Wrong generation, wrong lane and wrong request must not complete it.
        waiters.dispatch(
            6,
            RequestLane::Receipt,
            "req-1",
            RequestLaneReply::Receipt(RequestReceipt::default()),
        );
        waiters.dispatch(
            7,
            RequestLane::State,
            "req-1",
            RequestLaneReply::State(RequestState::default()),
        );
        waiters.dispatch(
            7,
            RequestLane::Receipt,
            "req-2",
            RequestLaneReply::Receipt(RequestReceipt::default()),
        );
        assert!(receiver.try_recv().is_err(), "a foreign reply completed it");
        waiters.dispatch(
            7,
            RequestLane::Receipt,
            "req-1",
            RequestLaneReply::Receipt(RequestReceipt {
                request_id: "req-1".to_owned(),
                ..RequestReceipt::default()
            }),
        );
        match receiver.try_recv() {
            Ok(Ok(RequestLaneReply::Receipt(receipt))) => assert_eq!(receipt.request_id, "req-1"),
            other => panic!("matching reply did not complete the waiter: {other:?}"),
        }
        drop(guard);
    }

    fn request_client() -> (DeviceWsClient, mpsc::Receiver<Frame>) {
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "token",
            Arc::default(),
        );
        let (outbound, receiver) = mpsc::channel(8);
        client.request_slot.set(RequestHandle {
            outbound,
            generation: 3,
            frame_bytes: MAX_FRAME_BYTES as u64,
        });
        (client, receiver)
    }

    fn command_request(request_id: &str) -> HostRequest {
        HostRequest {
            request_id: request_id.to_owned(),
            host_id: "host".to_owned(),
            device_id: "device".to_owned(),
            kind: whalerein_proto::RequestKind::Command as i32,
            expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
            ..HostRequest::default()
        }
    }

    #[tokio::test]
    async fn submit_request_ws_completes_on_a_matching_receipt() {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        let task = tokio::spawn(async move {
            let frame = outbound.recv().await.expect("command frame");
            assert_eq!(frame.channel, device_command_channel("host", "device"));
            assert_eq!(frame.correlation, b"req-1".to_vec());
            assert_eq!(frame.kind, Some(FrameType::Publish));
            requests.dispatch(
                3,
                RequestLane::Receipt,
                "req-1",
                RequestLaneReply::Receipt(RequestReceipt {
                    request_id: "req-1".to_owned(),
                    status: whalerein_proto::OnlineStatus::Received as i32,
                    ..RequestReceipt::default()
                }),
            );
        });
        let receipt = client
            .submit_request_ws(&command_request("req-1"))
            .await
            .expect("receipt");
        assert_eq!(receipt.request_id, "req-1");
        task.await.expect("server task");
    }

    #[tokio::test]
    async fn submit_request_ws_maps_a_bodyless_rejected_receipt_to_a_forbidden_error() {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        tokio::spawn(async move {
            let _ = outbound.recv().await;
            requests.dispatch(
                3,
                RequestLane::Receipt,
                "req-1",
                RequestLaneReply::Receipt(RequestReceipt {
                    request_id: "req-1".to_owned(),
                    status: whalerein_proto::OnlineStatus::Rejected as i32,
                    ..RequestReceipt::default()
                }),
            );
        });
        let error = client
            .submit_request_ws(&command_request("req-1"))
            .await
            .expect_err("rejected receipt must fail");
        assert_eq!(error.status, Some(403));
        assert_eq!(error.code, Some(whalerein_proto::ErrorCode::Forbidden));
    }

    #[tokio::test]
    async fn submit_request_ws_returns_a_rejected_duplicate_receipt_for_recovery() {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        tokio::spawn(async move {
            let _ = outbound.recv().await;
            requests.dispatch(
                3,
                RequestLane::Receipt,
                "req-1",
                RequestLaneReply::Receipt(RequestReceipt {
                    request_id: "req-1".to_owned(),
                    command_id: "cmd-1".to_owned(),
                    status: whalerein_proto::OnlineStatus::Rejected as i32,
                    ..RequestReceipt::default()
                }),
            );
        });
        let mut request = command_request("req-1");
        request.command_id = "cmd-1".to_owned();
        let receipt = client
            .submit_request_ws(&request)
            .await
            .expect("a rejection naming the durable command must reach the command layer");
        assert_eq!(
            receipt.status,
            whalerein_proto::OnlineStatus::Rejected as i32
        );
        assert_eq!(receipt.command_id, "cmd-1");
        assert_eq!(receipt.request_id, "req-1");
    }

    #[tokio::test]
    async fn submit_request_ws_fails_fast_on_rejected_ack() {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        tokio::spawn(async move {
            let published = outbound.recv().await.expect("command frame");
            let request_id = String::from_utf8(published.correlation).expect("request id");
            requests.fail_request(
                3,
                &request_id,
                AccessError {
                    code: Some(whalerein_proto::ErrorCode::Unauthorized),
                    ..AccessError::protocol("Access refused the WebSocket publish")
                },
            );
        });
        let error = client
            .submit_request_ws(&command_request("req-ack-err"))
            .await
            .expect_err("rejected ack must fail fast");
        assert_eq!(error.code, Some(whalerein_proto::ErrorCode::Unauthorized));
    }

    #[tokio::test]
    async fn a_rejected_publish_ack_maps_wire_code_one_to_forbidden() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let _ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("ws accept");
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .expect("connect");
        let (mut sink, _stream) = ws_stream.split();

        let (client, _outbound) = request_client();
        let (guard, mut waiter) = client
            .requests
            .register(3, "req-ack-wire", RequestLane::Receipt)
            .expect("register waiter");
        let ack = Frame {
            kind: Some(FrameType::Ack),
            error_code: 1,
            correlation: b"req-ack-wire".to_vec(),
            ..Frame::default()
        };
        let outcome = client
            .handle_frame(
                ack,
                3,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut sink,
            )
            .await;
        assert!(matches!(outcome, FrameOutcome::Continue));
        match waiter.try_recv() {
            Ok(Err(error)) => assert_eq!(
                error.code,
                Some(whalerein_proto::ErrorCode::Forbidden),
                "Access ACK code 1 is forbidden"
            ),
            other => panic!("expected a forbidden ACK failure, got {other:?}"),
        }
        drop(guard);
        server.abort();
    }

    #[tokio::test]
    async fn submit_request_ws_preserves_a_retryable_receipt_failure() {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        tokio::spawn(async move {
            let _ = outbound.recv().await.expect("command frame");
            requests.dispatch(
                3,
                RequestLane::Receipt,
                "req-1",
                RequestLaneReply::Failure {
                    terminal: false,
                    status: Some(503),
                    detail: "temporarily unavailable",
                    hint: LaneHint::default(),
                },
            );
        });
        let error = client
            .submit_request_ws(&command_request("req-1"))
            .await
            .expect_err("retryable receipt failure must fail the submission");
        assert!(
            error.is_retryable_transport(),
            "a 503 receipt reply must stay retryable, got {error:?}"
        );
    }

    #[tokio::test]
    async fn read_request_ws_preserves_terminal_application_statuses() {
        for (wire, expected) in [
            (403u32, whalerein_proto::ErrorCode::Forbidden),
            (404, whalerein_proto::ErrorCode::NotFound),
            (409, whalerein_proto::ErrorCode::Conflict),
        ] {
            let (client, mut outbound) = request_client();
            let requests = client.requests.clone();
            let task = tokio::spawn(async move {
                let _ = outbound.recv().await.expect("read frame");
                let failure = status_reply(wire).expect("terminal lane status");
                requests.dispatch(3, RequestLane::State, "req-1", failure);
            });
            let error = client
                .read_request_ws("req-1")
                .await
                .expect_err("an application status must fail the read");
            assert_eq!(error.status, Some(wire as u16), "wire status {wire}");
            assert_eq!(error.code, Some(expected), "wire status {wire}");
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn a_receipt_error_frame_fails_the_pending_submission_retryably() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let _ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("ws accept");
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .expect("connect");
        let (mut sink, _stream) = ws_stream.split();

        let (client, _outbound) = request_client();
        let (guard, mut waiter) = client
            .requests
            .register(3, "req-receipt-503", RequestLane::Receipt)
            .expect("register waiter");
        let frame = Frame {
            kind: Some(FrameType::Deliver),
            flags: FLAG_RELIABLE,
            message_id: 7,
            error_code: 503,
            channel: client.receipt_channel(),
            correlation: b"req-receipt-503".to_vec(),
            ..Frame::default()
        };
        let outcome = client
            .handle_frame(
                frame,
                3,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut sink,
            )
            .await;
        assert!(matches!(outcome, FrameOutcome::Continue));
        match waiter.try_recv() {
            Ok(Ok(RequestLaneReply::Failure { terminal, .. })) => {
                assert!(!terminal, "a 503 receipt status must be retryable")
            }
            other => panic!("expected a retryable receipt failure, got {other:?}"),
        }
        drop(guard);
        server.abort();
    }

    #[tokio::test]
    async fn read_and_heartbeat_round_trips_use_their_own_lanes() {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        tokio::spawn(async move {
            let read = outbound.recv().await.expect("read frame");
            assert_eq!(read.channel, device_read_channel("host", "device"));
            requests.dispatch(
                3,
                RequestLane::State,
                "req-1",
                RequestLaneReply::State(RequestState {
                    request_id: "req-1".to_owned(),
                    ..RequestState::default()
                }),
            );
            let heartbeat = outbound.recv().await.expect("heartbeat frame");
            assert_eq!(
                heartbeat.channel,
                device_heartbeat_channel("host", "device")
            );
            requests.dispatch(
                3,
                RequestLane::HeartbeatAck,
                "req-1",
                RequestLaneReply::HeartbeatAck,
            );
        });
        let state = client.read_request_ws("req-1").await.expect("state");
        assert_eq!(state.request_id, "req-1");
        client
            .heartbeat_request_ws("req-1")
            .await
            .expect("heartbeat ack");
    }

    #[tokio::test]
    async fn request_lane_call_times_out_and_fails_closed() {
        let (client, _outbound) = request_client();
        let error = client
            .request_lane_call(
                RequestLane::State,
                device_read_channel("host", "device"),
                "req-1",
                Vec::new(),
                0,
                Duration::from_millis(10),
            )
            .await
            .expect_err("no reply must time out");
        assert_eq!(error.kind, super::super::AccessErrorKind::WaitTimeout);
        assert!(
            error.is_retryable_transport(),
            "an RPC reply timeout is retryable inside the command budget"
        );
    }

    #[test]
    fn request_lane_faults_report_the_attempt_generation_and_reason() {
        let (client, _outbound) = request_client();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&reports);
        let lane = RequestLaneClient::with_fault_reporter(
            Arc::new(client),
            Arc::new(move |generation, reason| {
                sink.lock().expect("reports").push((generation, reason));
            }),
        );
        lane.report_failure(
            Some(3),
            &Err::<(), _>(AccessError::wait_timeout("timed out")),
        );
        lane.report_failure(Some(3), &Err::<(), _>(AccessError::transport("closed")));
        lane.report_failure(Some(3), &Err::<(), _>(AccessError::protocol("rejected")));
        lane.report_failure(None, &Err::<(), _>(AccessError::wait_timeout("timed out")));
        assert_eq!(
            *reports.lock().expect("reports"),
            vec![(3, "reply_timeout"), (3, "transport_error")]
        );
    }

    #[tokio::test]
    async fn concurrent_waiters_for_the_same_lane_share_one_reply() {
        let waiters = RequestWaiters::default();
        let (_first, mut first) = waiters
            .register(3, "req-1", RequestLane::Receipt)
            .expect("register");
        let (_second, mut second) = waiters
            .register(3, "req-1", RequestLane::Receipt)
            .expect("register");
        // A different lane or generation is a distinct call and stays legal.
        let (_state, mut state) = waiters
            .register(3, "req-1", RequestLane::State)
            .expect("register");
        waiters.dispatch(
            3,
            RequestLane::Receipt,
            "req-1",
            RequestLaneReply::Receipt(RequestReceipt {
                request_id: "req-1".to_owned(),
                ..RequestReceipt::default()
            }),
        );
        for receiver in [&mut first, &mut second] {
            match receiver.try_recv() {
                Ok(Ok(RequestLaneReply::Receipt(receipt))) => {
                    assert_eq!(receipt.request_id, "req-1")
                }
                other => panic!("shared waiter did not receive the reply: {other:?}"),
            }
        }
        assert!(
            state.try_recv().is_err(),
            "a receipt must not complete the state waiter"
        );
    }

    #[tokio::test]
    async fn pending_calls_fail_retryable_after_a_disconnect() {
        let waiters = RequestWaiters::default();
        let (guard, mut receiver) = waiters
            .register(3, "req-1", RequestLane::Receipt)
            .expect("register");
        waiters.fail_all(&|| AccessError::transport("the WebSocket request lane disconnected"));
        match receiver.try_recv() {
            Ok(Err(error)) => {
                assert!(
                    error.is_retryable_transport(),
                    "disconnect must stay retryable"
                )
            }
            other => panic!("pending call did not fail: {other:?}"),
        }
        drop(guard);
    }

    #[tokio::test]
    async fn permit_refresh_replaces_the_presented_token() {
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "stale",
            Arc::default(),
        );
        assert_eq!(
            client.refresh_permit().await,
            PermitRefresh::Pending,
            "no callback leaves the permit pending"
        );
        assert_eq!(client.current_token(), "stale");

        let refreshed = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "stale",
            Arc::default(),
        )
        .with_permit_refresh(Arc::new(|| {
            Box::pin(async {
                PermitRefresh::Fresh {
                    token: "fresh".to_owned(),
                    expires_at: 1_000,
                }
            })
        }));
        assert_eq!(
            refreshed.refresh_permit().await,
            PermitRefresh::Fresh {
                token: "fresh".to_owned(),
                expires_at: 1_000,
            }
        );
        assert_eq!(refreshed.current_token(), "fresh");
        assert_eq!(refreshed.permit_expiry(), Some(1_000));
        assert_eq!(
            refreshed.refresh_permit().await,
            PermitRefresh::Pending,
            "an unchanged permit must not be presented again"
        );

        let rejected = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "stale",
            Arc::default(),
        )
        .with_permit_refresh(Arc::new(|| Box::pin(async { PermitRefresh::Rejected })));
        assert_eq!(rejected.refresh_permit().await, PermitRefresh::Rejected);
        assert_eq!(rejected.current_token(), "stale");

        let empty = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "stale",
            Arc::default(),
        )
        .with_permit_refresh(Arc::new(|| {
            Box::pin(async {
                PermitRefresh::Fresh {
                    token: String::new(),
                    expires_at: 1_000,
                }
            })
        }));
        assert_eq!(empty.refresh_permit().await, PermitRefresh::Pending);
        assert_eq!(
            empty.current_token(),
            "stale",
            "an empty permit replaced a live one"
        );
    }

    #[test]
    fn renewal_starts_when_a_third_of_the_ttl_remains() {
        assert_eq!(
            permit_renew_delay(1_300, 1_000),
            Duration::from_secs(200),
            "a five-minute permit starts renewal with 100 s left"
        );
        assert_eq!(
            permit_renew_delay(1_030, 1_000),
            Duration::from_secs(20),
            "a short permit keeps a proportional lead"
        );
        assert_eq!(
            permit_renew_delay(1_000, 1_000),
            Duration::from_secs(1),
            "an already expiring permit retries without a zero-delay spin"
        );
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn a_rejected_permit_reconnects_with_the_renewed_permit() {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (auth_tx, auth_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("first accept");
            let mut first = tokio_tungstenite::accept_hdr_async(
                stream,
                |_request: &Request, mut response: Response| {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            WS_SUBPROTOCOL,
                        ),
                    );
                    Ok::<Response, ErrorResponse>(response)
                },
            )
            .await
            .expect("first handshake");
            // The idle permit expires and Access rejects it with 4401.
            first
                .close(Some(CloseFrame {
                    code: CloseCode::Library(4401),
                    reason: "permit expired".into(),
                }))
                .await
                .expect("close");
            drop(first);

            let (stream, _) = listener.accept().await.expect("second accept");
            let mut auth_tx = Some(auth_tx);
            let _second = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &Request, mut response: Response| {
                    if let Some(auth_tx) = auth_tx.take() {
                        let header = request
                            .headers()
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        let _ = auth_tx.send(header);
                    }
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            WS_SUBPROTOCOL,
                        ),
                    );
                    Ok::<Response, ErrorResponse>(response)
                },
            )
            .await
            .expect("second handshake");
            // Keep the renewed connection open until the client stops.
            std::future::pending::<()>().await;
        });

        let now = crate::util::now_unix_ms() as u64 / 1_000;
        let calls = Arc::new(AtomicU64::new(0));
        let calls_for_refresh = calls.clone();
        let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
        settings.ping_interval = Duration::from_millis(100);
        let client = DeviceWsClient::with_diagnostics(
            settings,
            "host",
            "device",
            "permit-1",
            Arc::default(),
        )
        .with_permit_expiry(now + 120)
        .with_permit_refresh(Arc::new(move || {
            let calls = calls_for_refresh.clone();
            Box::pin(async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    PermitRefresh::Fresh {
                        token: "permit-2".to_owned(),
                        expires_at: now + 240,
                    }
                } else {
                    // The shared policy has no newer permit yet; the client
                    // must keep retrying instead of failing closed.
                    PermitRefresh::Pending
                }
            })
        }));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_run = stop.clone();
        let runner = tokio::spawn(async move {
            client
                .run(
                    || stop_for_run.load(Ordering::SeqCst),
                    |_| true,
                    |_| true,
                    |_| true,
                    |_| true,
                    |_| (),
                    None,
                )
                .await
        });

        let authorization = tokio::time::timeout(Duration::from_secs(5), auth_rx)
            .await
            .expect("the rejected connection must reconnect")
            .expect("authorization header");
        assert_eq!(
            authorization, "Bearer permit-2",
            "the reconnect must present the renewed permit"
        );
        stop.store(true, Ordering::SeqCst);
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .expect("client stops")
            .expect("runner task");
        assert!(
            outcome.is_ok(),
            "one rejection with a fresh permit followed by success is not terminal"
        );
        server.abort();
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn an_idle_connection_renews_and_reauthenticates_without_reconnecting() {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let callback = |_request: &Request, mut response: Response| {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                Ok::<Response, ErrorResponse>(response)
            };
            let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback)
                .await
                .expect("ws accept");
            loop {
                match ws.next().await {
                    Some(Ok(WsMessage::Binary(bytes))) => {
                        let frame = Frame::decode(&bytes).expect("decode client frame");
                        if frame.kind == Some(FrameType::Reauth) && frame.body == b"permit-2" {
                            return frame.body;
                        }
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        let _ = ws.send(WsMessage::Pong(payload)).await;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => return Vec::new(),
                }
            }
        });

        let now = crate::util::now_unix_ms() as u64 / 1_000;
        let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
        settings.ping_interval = Duration::from_millis(100);
        let client = Arc::new(
            DeviceWsClient::with_diagnostics(
                settings,
                "host",
                "device",
                "permit-1",
                Arc::default(),
            )
            .with_permit_expiry(now + 2)
            .with_permit_refresh(Arc::new(move || {
                Box::pin(async move {
                    PermitRefresh::Fresh {
                        token: "permit-2".to_owned(),
                        expires_at: now + 120,
                    }
                })
            })),
        );
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_run = stop.clone();
        let runner = tokio::spawn(async move {
            client
                .run(
                    || stop_for_run.load(Ordering::SeqCst),
                    |_| true,
                    |_| true,
                    |_| true,
                    |_| true,
                    |_| (),
                    None,
                )
                .await
        });

        let reauth = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the idle connection must renew its permit")
            .expect("server");
        assert_eq!(
            reauth, b"permit-2",
            "the renewed permit must be presented in-band"
        );
        stop.store(true, Ordering::SeqCst);
        let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .expect("client stops")
            .expect("runner task");
        assert!(outcome.is_ok(), "an idle renewal must not end the session");
    }

    #[tokio::test]
    async fn reliable_state_error_and_expired_reply_still_send_ack() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("ws accept");
            let mut acked = Vec::new();
            for _ in 0..2 {
                let msg = ws.next().await.expect("ack msg").expect("ws ok");
                if let WsMessage::Binary(bytes) = msg {
                    let frame = Frame::decode(&bytes).expect("decode ack");
                    assert_eq!(frame.kind, Some(FrameType::Ack));
                    acked.push(frame.message_id);
                }
            }
            acked
        });

        let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .expect("connect");
        let (mut sink, _stream) = ws_stream.split();
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "token",
            Arc::default(),
        );

        // 1. Reliable state error reply (e.g. 404) must still ACK message_id=41.
        let state_err = Frame {
            kind: Some(FrameType::Deliver),
            flags: FLAG_RELIABLE,
            message_id: 41,
            error_code: 404,
            channel: client.state_channel(),
            correlation: b"req-404".to_vec(),
            ..Frame::default()
        };
        let out = client
            .handle_frame(
                state_err,
                1,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut sink,
            )
            .await;
        assert!(matches!(out, FrameOutcome::Continue));

        // 2. Reliable expired query reply must still ACK message_id=42.
        let expired_result = HostResult {
            request_id: "req-exp".to_owned(),
            host_id: "host".to_owned(),
            status: whalerein_proto::OnlineStatus::Succeeded as i32,
            protocol_version: 1,
            relay_version: transport::RELAY_EPOCH_V6,
            ..HostResult::default()
        };
        let expired_reply = Frame {
            kind: Some(FrameType::Deliver),
            flags: FLAG_RELIABLE,
            message_id: 42,
            deadline_unix_ms: 1,
            channel: client.reply_channel(),
            correlation: b"req-exp".to_vec(),
            body: expired_result.encode_to_vec(),
            ..Frame::default()
        };
        let out = client
            .handle_frame(
                expired_reply,
                1,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut |_| panic!("expired reply must not invoke on_reply"),
                &mut sink,
            )
            .await;
        assert!(matches!(out, FrameOutcome::Continue));

        let acked = server.await.expect("server");
        assert_eq!(acked, vec![41, 42]);
    }

    #[test]
    fn the_upgrade_must_echo_the_whalerein_subprotocol() {
        let response = |protocol: Option<&'static str>| {
            let mut builder = tokio_tungstenite::tungstenite::http::Response::builder().status(101);
            if let Some(protocol) = protocol {
                builder = builder.header("sec-websocket-protocol", protocol);
            }
            builder.body(()).expect("response")
        };
        assert!(verify_subprotocol(&response(Some(WS_SUBPROTOCOL))).is_ok());
        let wrong = verify_subprotocol(&response(Some("chat")))
            .expect_err("a foreign subprotocol must be refused");
        assert_eq!(
            wrong.code,
            Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
            "a missing contract must fail closed, not reconnect forever"
        );
        assert!(
            verify_subprotocol(&response(None)).is_err(),
            "an Access node that does not negotiate whalerein.v1 is incompatible"
        );
    }

    #[test]
    fn missing_websocket_endpoint_refusals_stay_retryable_until_repeated() {
        let http_error = |status: u16| {
            let response: tokio_tungstenite::tungstenite::http::Response<Option<Vec<u8>>> =
                tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(status)
                    .body(None)
                    .expect("response");
            tokio_tungstenite::tungstenite::Error::Http(Box::new(response))
        };
        for status in [404u16, 405, 426] {
            let error = handshake_error(&http_error(status));
            assert_eq!(error.status, Some(status));
            assert!(
                !is_terminal_handshake(&error),
                "HTTP {status} must stay retryable while a rolling deploy replaces the endpoint"
            );
            assert!(
                is_endpoint_refusal(&error),
                "HTTP {status} must count as an endpoint refusal"
            );
        }
        for refusals in 1..MAX_ENDPOINT_REFUSALS {
            assert_eq!(
                next_endpoint_refusal(refusals - 1),
                Some(refusals),
                "refusal {refusals} of {MAX_ENDPOINT_REFUSALS} must stay retryable"
            );
        }
        assert_eq!(
            next_endpoint_refusal(MAX_ENDPOINT_REFUSALS - 1),
            None,
            "the bound must end the reconnect loop"
        );
        let incompatible = endpoint_incompatible(&handshake_error(&http_error(426)));
        assert_eq!(
            incompatible.code,
            Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible)
        );
        assert!(
            is_terminal_handshake(&incompatible),
            "a repeated refusal must be terminal for Core"
        );
        assert!(
            incompatible.message.contains("upgrade Access"),
            "the terminal refusal must stay actionable: {}",
            incompatible.message
        );
        let transient = handshake_error(&http_error(503));
        assert!(
            !is_terminal_handshake(&transient),
            "a temporary Access outage stays retryable"
        );
        assert!(!is_endpoint_refusal(&transient));
        let quota = handshake_error(&http_error(429));
        assert_eq!(quota.status, Some(429));
        assert!(
            !is_terminal_handshake(&quota),
            "a quota-blocked handshake must stay retryable until the reset"
        );
        assert!(!is_endpoint_refusal(&quota));
        let credential = handshake_error(&http_error(403));
        assert!(
            is_terminal_handshake(&credential),
            "a 403 handshake stays a terminal credential rejection"
        );
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn endpoint_refusals_reconnect_until_the_access_endpoint_appears() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_accepted = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            // The old Access node still answers the upgrade path with 404.
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.expect("old node accept");
                server_accepted.fetch_add(1, Ordering::SeqCst);
                let refused = tokio_tungstenite::accept_hdr_async(
                    stream,
                    |_request: &Request, _response: Response| {
                        let refusal = tokio_tungstenite::tungstenite::http::Response::builder()
                            .status(404)
                            .body(Some("no such endpoint".to_owned()))
                            .expect("refusal");
                        Err(refusal)
                    },
                )
                .await;
                assert!(refused.is_err(), "the old node must refuse the upgrade");
            }

            // The rolling deploy finishes and the new endpoint accepts.
            let (stream, _) = listener.accept().await.expect("new node accept");
            server_accepted.fetch_add(1, Ordering::SeqCst);
            let stream = tokio_tungstenite::accept_hdr_async(
                stream,
                |_request: &Request, mut response: Response| {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        WS_SUBPROTOCOL.parse().expect("subprotocol"),
                    );
                    Ok(response)
                },
            )
            .await
            .expect("the new endpoint must accept");
            let (_tx, mut rx) = stream.split();
            let _ = rx.next().await;
        });

        let mut settings = test_settings();
        settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
        let client =
            DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
        let subscribed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let subscribed_check = Arc::clone(&subscribed);
        let result = client
            .run(
                || subscribed_check.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |event| {
                    if matches!(event, WsConnectionEvent::Subscribed { .. }) {
                        subscribed.store(true, Ordering::SeqCst);
                    }
                },
                None,
            )
            .await;
        assert!(
            result.is_ok(),
            "two endpoint refusals must not stop the reconnect loop: {result:?}"
        );
        assert!(
            subscribed.load(Ordering::SeqCst),
            "the client must connect once the deployed endpoint appears"
        );
        assert_eq!(accepted.load(Ordering::SeqCst), 3);
        server.await.expect("server task");
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn repeated_endpoint_refusals_become_a_terminal_upgrade_error() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_accepted = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            for status in [404u16, 405, 426] {
                let (stream, _) = listener.accept().await.expect("accept");
                server_accepted.fetch_add(1, Ordering::SeqCst);
                let refused = tokio_tungstenite::accept_hdr_async(
                    stream,
                    move |_request: &Request, _response: Response| {
                        let refusal = tokio_tungstenite::tungstenite::http::Response::builder()
                            .status(status)
                            .body(Some("no such endpoint".to_owned()))
                            .expect("refusal");
                        Err(refusal)
                    },
                )
                .await;
                assert!(refused.is_err(), "the endpoint must stay refused");
            }
        });

        let mut settings = test_settings();
        settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
        let client =
            DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
        let error = client
            .run(
                || false,
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |_| {},
                None,
            )
            .await
            .expect_err("repeated refusals must stop the reconnect loop");
        assert_eq!(
            error.code,
            Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
            "the bound must surface the protocol upgrade error"
        );
        assert!(
            error.message.contains("upgrade Access"),
            "the user-visible message must name the upgrade: {}",
            error.message
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            MAX_ENDPOINT_REFUSALS as usize,
            "the client must stop after the documented retry bound"
        );
        server.await.expect("server task");
    }

    #[test]
    fn a_negative_wire_deadline_decodes_as_no_deadline() {
        let wire = whalerein_proto::WsFrame {
            r#type: FrameType::Deliver as i32,
            deadline_unix_ms: -1,
            ..whalerein_proto::WsFrame::default()
        };
        let frame = Frame::decode(&wire.encode_to_vec()).expect("decode");
        assert_eq!(
            frame.deadline_unix_ms, 0,
            "a negative deadline must not become a near-infinite u64"
        );
    }

    #[test]
    fn an_unknown_frame_type_keeps_the_identity_needed_to_acknowledge_it() {
        let unknown_type = whalerein_proto::WsFrame {
            r#type: 99,
            flags: u32::from(FLAG_RELIABLE),
            message_id: 7,
            ..whalerein_proto::WsFrame::default()
        };
        let bytes = unknown_type.encode_to_vec();
        assert!(Frame::decode(&bytes).is_err());
        assert_eq!(ack_target_for_undecodable(&bytes), Some((7, true)));

        // An unknown flag bit with no reliable bit needs no acknowledgement.
        let unknown_flag = whalerein_proto::WsFrame {
            r#type: FrameType::Deliver as i32,
            flags: 0x2,
            message_id: 8,
            ..whalerein_proto::WsFrame::default()
        };
        let bytes = unknown_flag.encode_to_vec();
        assert!(Frame::decode(&bytes).is_err());
        assert_eq!(ack_target_for_undecodable(&bytes), Some((8, false)));

        // A frame that is not a canonical WsFrame carries no identity.
        assert_eq!(ack_target_for_undecodable(&[0xff, 0x00, 0xff]), None);
    }

    #[tokio::test]
    async fn a_corrupt_reliable_delivery_is_acknowledged_and_dropped() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("ws accept");
            let msg = ws.next().await.expect("ack msg").expect("ws ok");
            let WsMessage::Binary(bytes) = msg else {
                panic!("expected a binary acknowledgement")
            };
            Frame::decode(&bytes).expect("decode ack").message_id
        });

        let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .expect("connect");
        let (mut sink, _stream) = ws_stream.split();
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "token",
            Arc::default(),
        );
        let corrupt = Frame {
            kind: Some(FrameType::Deliver),
            flags: FLAG_RELIABLE,
            message_id: 43,
            channel: client.event_channel(),
            body: b"not a protobuf envelope".to_vec(),
            ..Frame::default()
        };
        let out = client
            .handle_frame(
                corrupt,
                1,
                &mut |_| panic!("a corrupt envelope must not reach the observer"),
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut sink,
            )
            .await;
        assert!(
            matches!(out, FrameOutcome::Continue),
            "one corrupt frame must not terminate the session"
        );
        assert_eq!(server.await.expect("server"), 43);
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn presence_frames_emit_state_events_and_ack_only_reliable_ones() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                |_request: &Request, mut response: Response| {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            WS_SUBPROTOCOL,
                        ),
                    );
                    Ok::<Response, ErrorResponse>(response)
                },
            )
            .await
            .expect("ws accept");
            for (message_id, body, reliable) in [
                // A two-byte body is not a presence snapshot: a reliable frame
                // is still acknowledged so Access releases its pending slot.
                (40u64, vec![1u8, 0], true),
                // An unknown snapshot value is forward-compatible noise.
                (41, vec![2u8], true),
                // A reliable offline transition and a best-effort online one.
                (42, vec![0u8], true),
                (43, vec![1u8], false),
            ] {
                let frame = Frame {
                    kind: Some(FrameType::Deliver),
                    flags: if reliable { FLAG_RELIABLE } else { 0 },
                    message_id,
                    channel: presence_channel("host"),
                    body,
                    ..Frame::default()
                };
                ws.send(WsMessage::Binary(frame.encode().expect("presence").into()))
                    .await
                    .expect("send presence");
            }
            // Every reliable presence frame owes an acknowledgement, including
            // the ones whose body this build drops.
            tokio::time::timeout(Duration::from_secs(5), async move {
                let mut acknowledged = Vec::new();
                while acknowledged.len() < 3 {
                    let Some(Ok(WsMessage::Binary(bytes))) = ws.next().await else {
                        break;
                    };
                    let Ok(frame) = Frame::decode(&bytes) else {
                        continue;
                    };
                    if frame.kind == Some(FrameType::Ack) {
                        acknowledged.push(frame.message_id);
                    }
                }
                acknowledged
            })
            .await
            .expect("presence acknowledgements")
        });

        let mut settings = test_settings();
        settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
        let client =
            DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
        let presence = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (presence_sink, stop_flag) = (Arc::clone(&presence), Arc::clone(&stop));
        let result = client
            .run(
                || stop_flag.load(Ordering::SeqCst),
                |_| panic!("presence frames must not reach the control lane"),
                |_| panic!("presence frames must not reach the live lane"),
                |_| panic!("presence frames must not reach the notice lane"),
                |_| panic!("presence frames must not reach the reply lane"),
                |event| {
                    if let WsConnectionEvent::HostPresence { online } = event {
                        let mut presence = presence_sink.lock().expect("presence");
                        presence.push(online);
                        if presence.len() == 2 {
                            stop_flag.store(true, Ordering::SeqCst);
                        }
                    }
                },
                None,
            )
            .await;
        assert!(result.is_ok(), "presence frames must not end the session");
        assert_eq!(*presence.lock().expect("presence"), vec![false, true]);
        assert_eq!(server.await.expect("server"), vec![40, 41, 42]);
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn upgrade_host_online_header_emits_presence_before_subscribed() {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let _ws = tokio_tungstenite::accept_hdr_async(
                tcp,
                |_request: &Request, mut response: Response| {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            WS_SUBPROTOCOL,
                        ),
                    );
                    response.headers_mut().insert(
                        HOST_ONLINE_HEADER,
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static("0"),
                    );
                    Ok::<Response, ErrorResponse>(response)
                },
            )
            .await
            .expect("ws accept");
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let mut settings = test_settings();
        settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
        let client =
            DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (events_sink, stop_flag) = (Arc::clone(&events), Arc::clone(&stop));
        let result = client
            .run(
                || stop_flag.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |event| {
                    let mut log = events_sink.lock().expect("events");
                    match event {
                        WsConnectionEvent::Connected { .. } => log.push("connected"),
                        WsConnectionEvent::HostPresence { online: false } => {
                            log.push("presence:offline")
                        }
                        WsConnectionEvent::HostPresence { online: true } => {
                            log.push("presence:online")
                        }
                        WsConnectionEvent::Subscribed { .. } => {
                            log.push("subscribed");
                            stop_flag.store(true, Ordering::SeqCst);
                        }
                        WsConnectionEvent::Disconnected => log.push("disconnected"),
                    }
                },
                None,
            )
            .await;
        assert!(result.is_ok(), "handshake must succeed: {result:?}");
        assert_eq!(
            *events.lock().expect("events"),
            vec!["connected", "presence:offline", "subscribed"],
            "initial presence must arrive before Subscribed so an offline Hub never flashes Connected"
        );
        server.await.expect("server");
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn a_full_session_subscribes_pings_reauths_publishes_and_reconnects() {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let authorizations = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_authorizations = Arc::clone(&authorizations);
        let server = tokio::spawn(async move {
            // Connection 1: subscribe, answer a server ping, accept REAUTH and
            // one PUBLISH, then reject the permit with 4401.
            let (stream, _) = listener.accept().await.expect("first accept");
            let auth = Arc::clone(&server_authorizations);
            let mut first = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &Request, mut response: Response| {
                    let header = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    auth.lock().expect("authorizations").push(header);
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            WS_SUBPROTOCOL,
                        ),
                    );
                    Ok::<Response, ErrorResponse>(response)
                },
            )
            .await
            .expect("first handshake");
            first
                .send(WsMessage::Ping(b"server-ping".to_vec().into()))
                .await
                .expect("server ping");
            let mut saw_pong = false;
            let mut saw_reauth = false;
            let mut saw_publish = false;
            while !(saw_pong && saw_reauth && saw_publish) {
                match first.next().await.expect("client frame").expect("socket") {
                    WsMessage::Pong(payload) => {
                        assert_eq!(payload.as_ref(), b"server-ping");
                        saw_pong = true;
                    }
                    WsMessage::Ping(payload) => {
                        first.send(WsMessage::Pong(payload)).await.expect("pong");
                    }
                    WsMessage::Binary(bytes) => {
                        let frame = Frame::decode(&bytes).expect("decode client frame");
                        match frame.kind {
                            Some(FrameType::Reauth) => {
                                assert_eq!(frame.body, b"permit-1");
                                saw_reauth = true;
                            }
                            Some(FrameType::Publish) => {
                                assert_eq!(frame.correlation, b"req-1");
                                saw_publish = true;
                                let ack = Frame {
                                    kind: Some(FrameType::Ack),
                                    message_id: frame.message_id,
                                    ..Frame::default()
                                };
                                first
                                    .send(WsMessage::Binary(ack.encode().unwrap().into()))
                                    .await
                                    .expect("publish ack");
                            }
                            _ => {}
                        }
                    }
                    WsMessage::Close(_) => break,
                    _ => {}
                }
            }
            first
                .close(Some(CloseFrame {
                    code: CloseCode::Library(4401),
                    reason: "permit expired".into(),
                }))
                .await
                .expect("permit close");
            drop(first);

            // Connection 2: the renewed permit must be presented, and the
            // connection stays healthy until the client is asked to stop.
            let (stream, _) = listener.accept().await.expect("second accept");
            let auth = Arc::clone(&server_authorizations);
            let mut second = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &Request, mut response: Response| {
                    let header = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    auth.lock().expect("authorizations").push(header);
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            WS_SUBPROTOCOL,
                        ),
                    );
                    Ok::<Response, ErrorResponse>(response)
                },
            )
            .await
            .expect("second handshake");
            second
                .send(WsMessage::Ping(b"server-ping-2".to_vec().into()))
                .await
                .expect("second ping");
            let mut saw_pong = false;
            while !saw_pong {
                match second.next().await.expect("second frame").expect("socket") {
                    WsMessage::Pong(payload) => {
                        assert_eq!(payload.as_ref(), b"server-ping-2");
                        saw_pong = true;
                    }
                    WsMessage::Ping(payload) => {
                        second.send(WsMessage::Pong(payload)).await.expect("pong");
                    }
                    WsMessage::Close(_) => return,
                    _ => {}
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(Ok(message)) = second.next().await {
                    if matches!(message, WsMessage::Close(_)) {
                        break;
                    }
                }
            })
            .await;
        });

        let now = crate::util::now_unix_ms();
        let now_secs = u64::try_from(now).unwrap_or(0) / 1_000;
        let calls = Arc::new(AtomicU64::new(0));
        let calls_for_refresh = Arc::clone(&calls);
        let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
        settings.ping_interval = Duration::from_millis(100);
        settings.reauth_interval = Some(Duration::from_millis(50));
        let client = DeviceWsClient::with_diagnostics(
            settings,
            "host",
            "device",
            "permit-1",
            Arc::default(),
        )
        .with_permit_refresh(Arc::new(move || {
            let calls = Arc::clone(&calls_for_refresh);
            Box::pin(async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    PermitRefresh::Fresh {
                        token: "permit-2".to_owned(),
                        expires_at: now_secs + 240,
                    }
                } else {
                    PermitRefresh::Pending
                }
            })
        }));

        let publisher_slot = Arc::new(PublisherSlot::default());
        let publisher_for_run = Arc::clone(&publisher_slot);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_run = Arc::clone(&stop);
        let stop_for_events = Arc::clone(&stop);
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events_for_run = Arc::clone(&events);
        let runner = tokio::spawn(async move {
            client
                .run(
                    || stop_for_run.load(Ordering::SeqCst),
                    |_| true,
                    |_| true,
                    |_| true,
                    |_| true,
                    move |event| {
                        let label = match event {
                            WsConnectionEvent::Connected { generation } => {
                                format!("connected:{generation}")
                            }
                            WsConnectionEvent::Subscribed { generation } => {
                                format!("subscribed:{generation}")
                            }
                            WsConnectionEvent::HostPresence { online } => {
                                format!("presence:{online}")
                            }
                            WsConnectionEvent::Disconnected => "disconnected".to_owned(),
                        };
                        if label == "subscribed:2" {
                            stop_for_events.store(true, Ordering::SeqCst);
                        }
                        events_for_run.lock().expect("events").push(label);
                    },
                    Some(&publisher_for_run),
                )
                .await
        });

        // Wait for the first subscribed generation, then publish through the
        // slot the connection installed.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let subscribed = events
                    .lock()
                    .expect("events")
                    .iter()
                    .any(|event| event == "subscribed:1");
                if subscribed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first connection must subscribe");
        let request = HostRequest {
            request_id: "req-1".to_owned(),
            host_id: "host".to_owned(),
            device_id: "device".to_owned(),
            kind: whalerein_proto::RequestKind::Query as i32,
            expires_at_unix_ms: now + 30_000,
            body: vec![1, 2, 3],
            ..Default::default()
        };
        let publisher = publisher_slot
            .get()
            .expect("the connection installed a publisher");
        assert!(publisher.publish(&request).await.expect("publish") > 0);

        let outcome = tokio::time::timeout(Duration::from_secs(10), runner)
            .await
            .expect("the connection must reconnect after 4401")
            .expect("runner task");
        assert!(outcome.is_ok(), "a renewable permit is not terminal");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server")
            .expect("server task");

        let authorizations = authorizations.lock().unwrap();
        assert_eq!(
            *authorizations,
            vec!["Bearer permit-1".to_owned(), "Bearer permit-2".to_owned()],
            "the reconnect must present the renewed permit"
        );
        let events = events.lock().unwrap();
        assert_eq!(
            *events,
            vec![
                "connected:1".to_owned(),
                "subscribed:1".to_owned(),
                "disconnected".to_owned(),
                "connected:2".to_owned(),
                "subscribed:2".to_owned(),
            ]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn settings_and_idle_lane_helpers_cover_derived_endpoints_and_fail_closed() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let http = "http://127.0.0.1:8080/some/path";
        let settings = WsSettings::from_access_url(http).expect("http settings");
        assert_eq!(settings.endpoint.as_str(), "ws://127.0.0.1:8080/v1/ws");
        assert!(!settings.secure());
        assert!(settings.client_config().is_ok());
        assert!(WsSettings::from_access_url("http://access.test:8080/some/path").is_err());
        let secure = WsSettings::from_access_url("https://access.test").expect("https settings");
        assert_eq!(secure.endpoint.as_str(), "wss://access.test/v1/ws");
        assert!(secure.secure());
        assert!(WsSettings::from_access_url("ftp://access.test").is_err());
        assert!(WsSettings::from_access_url("https://user:password@access.test").is_err());

        let client = Arc::new(DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "token",
            Arc::default(),
        ));
        assert!(client.heartbeat_ack_channel().ends_with("/heartbeat-ack"));
        assert!(!client.permit_was_renewed());
        client.replace_token("fresh".to_owned());
        assert!(client.permit_was_renewed());
        client.note_connection_stable();
        assert!(!client.permit_was_renewed());
        assert!(client.request_handle().is_err());

        let request = HostRequest {
            request_id: "request-1".to_owned(),
            host_id: "host".to_owned(),
            ..Default::default()
        };
        let lane = RequestLaneClient::with_fault_reporter(Arc::clone(&client), Arc::new(|_, _| {}));
        assert!(lane.submit(&request).await.is_err());
        assert!(lane.read("request-1").await.is_err());
        assert!(lane.heartbeat("request-1").await.is_err());

        let cloud = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "token",
            Arc::default(),
        )
        .with_cloud_session("session-1".to_owned());
        assert_eq!(cloud.session_id.as_deref(), Some("session-1"));
        assert!(cloud.connection_id.starts_with("session-session-1-"));

        // Unknown or missing discriminators are rejected before any write.
        assert!(Frame::default().encode().is_err());
        let wire = whalerein_proto::WsFrame {
            r#type: 99,
            ..Default::default()
        };
        assert!(Frame::decode(&wire.encode_to_vec()).is_err());
        let oversized = Frame {
            kind: Some(FrameType::Publish),
            channel: "x".repeat(u16::MAX as usize + 1),
            ..Frame::default()
        };
        assert!(oversized.encode().is_err());
    }

    #[tokio::test]
    #[allow(clippy::result_large_err)]
    async fn handshake_401_refreshes_managed_permit_and_reconnects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            // First handshake arrives with the expired permit: refuse with 401.
            let (first, _) = listener.accept().await.expect("accept 1");
            let mut rejected = false;
            let _ = tokio_tungstenite::accept_hdr_async(
                first,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok());
                    if auth == Some("Bearer expired-permit") {
                        rejected = true;
                        let err = tokio_tungstenite::tungstenite::http::Response::builder()
                            .status(401)
                            .body(Some("permit expired".to_owned()))
                            .unwrap();
                        return Err(err);
                    }
                    Ok(resp)
                },
            )
            .await;
            assert!(rejected, "first handshake must use expired-permit");

            // Second handshake arrives with the renewed permit: accept and echo subprotocol.
            let (second, _) = listener.accept().await.expect("accept 2");
            let stream = tokio_tungstenite::accept_hdr_async(
                second,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    assert_eq!(
                        req.headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok()),
                        Some("Bearer fresh-permit")
                    );
                    resp.headers_mut().insert(
                        "sec-websocket-protocol",
                        WS_SUBPROTOCOL.parse().unwrap(),
                    );
                    Ok(resp)
                },
            )
            .await
            .expect("accept 2 handshake");
            let (_tx, mut rx) = stream.split();
            let _ = rx.next().await;
        });

        let mut settings = test_settings();
        settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_for_refresh = Arc::clone(&calls);
        let client = DeviceWsClient::with_diagnostics(
            settings,
            "host",
            "device",
            "expired-permit",
            Arc::default(),
        )
        .with_permit_refresh(Arc::new(move || {
            let calls = Arc::clone(&calls_for_refresh);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                PermitRefresh::Fresh {
                    token: "fresh-permit".to_owned(),
                    expires_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("clock")
                        .as_millis() as u64
                        + 300_000,
                }
            })
        }));

        let subscribed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let subscribed_check = Arc::clone(&subscribed);
        let result = client
            .run(
                || subscribed_check.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |event| {
                    if matches!(event, WsConnectionEvent::Subscribed { .. }) {
                        subscribed.store(true, Ordering::SeqCst);
                    }
                },
                None,
            )
            .await;
        assert!(
            result.is_ok(),
            "401 with managed refresh must recover: {result:?}"
        );
        assert!(subscribed.load(Ordering::SeqCst));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        server.await.expect("server task");
    }

    use crate::CoreError;

    const QUOTA_REASON: u32 = whalerein_proto::ErrorCode::QuotaExhausted as u32;

    #[test]
    fn frame_round_trips_the_reason_and_retry_hint() {
        let frame = Frame {
            kind: Some(FrameType::Deliver),
            error_code: 503,
            reason: QUOTA_REASON,
            retry_after_ms: 90_000,
            channel: "host/h/device/d/state".to_owned(),
            ..Frame::default()
        };
        let decoded = Frame::decode(&frame.encode().expect("encode")).expect("decode");
        assert_eq!(decoded, frame);
        let plain = Frame {
            kind: Some(FrameType::Deliver),
            ..Frame::default()
        };
        let decoded = Frame::decode(&plain.encode().expect("encode")).expect("decode");
        assert_eq!((decoded.reason, decoded.retry_after_ms), (0, 0));
    }

    /// A quota-blocked lane reply is retryable by status but must never be
    /// retried as a transport failure: it names the quota and its retry hint.
    #[test]
    fn a_quota_status_becomes_a_typed_quota_error_with_the_retry_hint() {
        let reply = status_reply_with(503, QUOTA_REASON, 1_500).expect("status reply");
        let RequestLaneReply::Failure {
            terminal,
            status,
            detail,
            hint,
        } = reply
        else {
            panic!("a status reply is a failure");
        };
        assert!(!terminal, "quota stays retryable after the reset");
        let error = reply_failure(terminal, status, detail, hint);
        assert!(error.quota_exhausted());
        assert!(!error.is_retryable_transport(), "{error:?}");
        assert_eq!(error.status, Some(503));
        assert_eq!(error.retry_after_ms, Some(1_500));
        assert!(matches!(
            CoreError::from(error),
            CoreError::QuotaExhausted {
                retry_after_ms: Some(1_500),
                ..
            }
        ));
        // An unknown reset keeps the typed error without a hint.
        let unknown = reply_failure(
            false,
            Some(503),
            "d",
            LaneHint {
                reason: QUOTA_REASON,
                retry_after_ms: 0,
            },
        );
        assert!(unknown.quota_exhausted());
        assert_eq!(unknown.retry_after_ms, None);
    }

    /// A plain 503, a reason on a non-503 status, and lost authority never turn
    /// into a quota error. Only 403 is authority lost.
    #[test]
    fn only_a_503_with_the_quota_reason_is_a_quota_error() {
        let plain = reply_failure(false, Some(503), "d", LaneHint::default());
        assert!(plain.is_retryable_transport());
        assert!(!plain.quota_exhausted());
        for status in [403u16, 404, 409] {
            let error = reply_failure(
                true,
                Some(status),
                "d",
                LaneHint {
                    reason: QUOTA_REASON,
                    retry_after_ms: 5,
                },
            );
            assert!(!error.quota_exhausted(), "status {status}");
            assert_eq!(error.retry_after_ms, None, "status {status}");
        }
        let lost = CoreError::from(reply_failure(true, Some(403), "d", LaneHint::default()));
        assert!(lost.device_authorization_lost());
        let quota = CoreError::from(reply_failure(
            false,
            Some(503),
            "d",
            LaneHint {
                reason: QUOTA_REASON,
                retry_after_ms: 1,
            },
        ));
        assert!(!quota.device_authorization_lost());
        let outage = CoreError::from(plain);
        assert!(!outage.device_authorization_lost());
    }

    #[tokio::test]
    async fn quota_statuses_reach_every_lane_call_as_quota_errors() {
        for lane in [
            RequestLane::Receipt,
            RequestLane::State,
            RequestLane::HeartbeatAck,
        ] {
            let (client, mut outbound) = request_client();
            let requests = client.requests.clone();
            tokio::spawn(async move {
                let _ = outbound.recv().await.expect("lane frame");
                let failure = status_reply_with(503, QUOTA_REASON, 2_000).expect("quota status");
                requests.dispatch(3, lane, "req-1", failure);
            });
            let error = match lane {
                RequestLane::Receipt => client
                    .submit_request_ws(&command_request("req-1"))
                    .await
                    .map(|_| ()),
                RequestLane::State => client.read_request_ws("req-1").await.map(|_| ()),
                RequestLane::HeartbeatAck => client.heartbeat_request_ws("req-1").await,
            }
            .expect_err("a quota status fails the call");
            assert!(error.quota_exhausted(), "{lane:?}: {error:?}");
            assert_eq!(error.retry_after_ms, Some(2_000), "{lane:?}");
            assert!(!error.is_retryable_transport(), "{lane:?}");
        }
    }

    #[tokio::test]
    async fn a_deliver_frame_with_a_quota_reason_dispatches_the_hint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let _ws = tokio_tungstenite::accept_async(tcp)
                .await
                .expect("ws accept");
            tokio::time::sleep(Duration::from_secs(1)).await;
        });
        let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .expect("connect");
        let (mut sink, _stream) = ws_stream.split();
        let (client, _outbound) = request_client();
        for (lane, channel) in [
            (RequestLane::Receipt, client.receipt_channel()),
            (RequestLane::State, client.state_channel()),
            (RequestLane::HeartbeatAck, client.heartbeat_ack_channel()),
        ] {
            let (guard, mut waiter) = client
                .requests
                .register(3, "req-q", lane)
                .expect("register waiter");
            let frame = Frame {
                kind: Some(FrameType::Deliver),
                flags: FLAG_RELIABLE,
                message_id: 7,
                error_code: 503,
                reason: QUOTA_REASON,
                retry_after_ms: 4_000,
                channel,
                correlation: b"req-q".to_vec(),
                ..Frame::default()
            };
            let outcome = client
                .handle_frame(
                    frame,
                    3,
                    &mut |_| true,
                    &mut |_| true,
                    &mut |_| true,
                    &mut |_| true,
                    &mut sink,
                )
                .await;
            assert!(matches!(outcome, FrameOutcome::Continue));
            match waiter.try_recv() {
                Ok(Ok(RequestLaneReply::Failure { terminal, hint, .. })) => {
                    assert!(!terminal, "{lane:?}");
                    assert_eq!(hint.reason, QUOTA_REASON, "{lane:?}");
                    assert_eq!(hint.retry_after_ms, 4_000, "{lane:?}");
                }
                other => panic!("expected a quota failure on {lane:?}, got {other:?}"),
            }
            drop(guard);
        }
        server.abort();
    }
}
