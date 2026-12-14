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
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use prost::Message;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::{connect_async, connect_async_tls_with_config, Connector, MaybeTlsStream};
use url::Url;
use whalerein_proto::{
    EventEnvelope, HostRequest, HostResult, RequestReceipt, RequestState, RequestStateNotice,
};

use super::transport::{self, TransportBudget};
use super::AccessError;
use crate::diagnostics::journal::{DiagnosticKind, Diagnostics};

/// Public WebSocket path every Access node serves.
pub const WS_PATH: &str = "/v1/ws";
/// The one accepted subprotocol version.
pub const WS_SUBPROTOCOL: &str = "whalerein.v1";
/// A hard-disconnected device must be observable promptly; the connection
/// sends a protocol ping on this cadence so a dead peer is detected without
/// waiting for TCP.
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(20);
/// Reauthentication cadence. A permit lives at most five minutes, so a fresh
/// permit is presented well before it expires.
#[allow(dead_code)]
pub const DEFAULT_REAUTH_INTERVAL: Duration = Duration::from_secs(120);
pub const BACKOFF_BASE: Duration = Duration::from_millis(500);
pub const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// Upper bound for the TCP + TLS + WebSocket upgrade handshake.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Upper bound for one durable request-lane submission or authoritative read.
const REQUEST_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound for one socket write or queue handoff. A peer that stops
/// reading must fail the connection instead of freezing reads, pings and RPCs.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Access reply status meaning "try again": every other non-zero status is a
/// terminal outcome for the addressed request.
const REPLY_RETRYABLE: u32 = 503;
/// Client-lease heartbeats are short and idempotent.
const HEARTBEAT_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Frame envelope version. The version is literal; a peer with another version
/// is refused as a protocol mismatch.
pub const FRAME_VERSION: u8 = 1;
/// Hard bound on one encoded frame, matching the Access listener bound.
pub const MAX_FRAME_BYTES: usize = 1 << 20;
/// A delivery that must be acknowledged and may be retried by the sender.
pub const FLAG_RELIABLE: u16 = 1;
/// A delivery that may be dropped under backpressure.
// Best-effort is the absence of the reliable bit; Access accepts only zero and
// FLAG_RELIABLE in the frame header.
pub const FLAG_BEST_EFFORT: u16 = 0;
/// Repeated reliable deliveries are ignored for this long.
const DEDUPE_WINDOW: Duration = Duration::from_secs(600);
const DEDUPE_CAPACITY: usize = 4096;

/// Frame types carried by the binary envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Subscribe = 1,
    Unsubscribe = 2,
    Publish = 3,
    Deliver = 4,
    Ack = 5,
    Ping = 6,
    Pong = 7,
    Reauth = 8,
    Close = 9,
}

impl FrameType {
    fn from_wire(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Subscribe,
            2 => Self::Unsubscribe,
            3 => Self::Publish,
            4 => Self::Deliver,
            5 => Self::Ack,
            6 => Self::Ping,
            7 => Self::Pong,
            8 => Self::Reauth,
            9 => Self::Close,
            _ => return None,
        })
    }
}

/// One binary frame. The encoding is fixed by the transport contract:
/// `version:u8, type:u8, flags:u16, message_id:u64, seq:u64,
/// deadline_unix_ms:u64, error_code:u32, channel_len:u16, channel,
/// correlation_len:u16, correlation, body_len:u32, body`, all big-endian.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Frame {
    pub kind: Option<FrameType>,
    pub flags: u16,
    pub message_id: u64,
    pub seq: u64,
    pub deadline_unix_ms: u64,
    pub error_code: u32,
    pub channel: String,
    pub correlation: Vec<u8>,
    pub body: Vec<u8>,
}

impl Frame {
    fn new(kind: FrameType) -> Self {
        Self {
            kind: Some(kind),
            ..Self::default()
        }
    }

    /// Encode exactly one frame. Lengths are validated against the envelope
    /// bounds before any byte is written.
    pub fn encode(&self) -> Result<Vec<u8>, AccessError> {
        let kind =
            self.kind
                .ok_or_else(|| AccessError::protocol("frame type is missing"))? as u8;
        let channel = self.channel.as_bytes();
        let channel_len = u16::try_from(channel.len())
            .map_err(|_| AccessError::protocol("frame channel is too long"))?;
        let correlation_len = u16::try_from(self.correlation.len())
            .map_err(|_| AccessError::protocol("frame correlation is too long"))?;
        let body_len = u32::try_from(self.body.len())
            .map_err(|_| AccessError::protocol("frame body is too long"))?;
        let total = 1
            + 1
            + 2
            + 8
            + 8
            + 8
            + 4
            + 2
            + channel.len()
            + 2
            + self.correlation.len()
            + 4
            + self.body.len();
        if total > MAX_FRAME_BYTES {
            return Err(AccessError::protocol("frame exceeds the size bound"));
        }
        let mut out = Vec::with_capacity(total);
        out.push(FRAME_VERSION);
        out.push(kind);
        out.extend_from_slice(&self.flags.to_be_bytes());
        out.extend_from_slice(&self.message_id.to_be_bytes());
        out.extend_from_slice(&self.seq.to_be_bytes());
        out.extend_from_slice(&self.deadline_unix_ms.to_be_bytes());
        out.extend_from_slice(&self.error_code.to_be_bytes());
        out.extend_from_slice(&channel_len.to_be_bytes());
        out.extend_from_slice(channel);
        out.extend_from_slice(&correlation_len.to_be_bytes());
        out.extend_from_slice(&self.correlation);
        out.extend_from_slice(&body_len.to_be_bytes());
        out.extend_from_slice(&self.body);
        Ok(out)
    }

    /// Decode exactly one frame, rejecting any trailing or missing byte.
    pub fn decode(bytes: &[u8]) -> Result<Self, AccessError> {
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(AccessError::protocol("frame exceeds the size bound"));
        }
        let mut cursor = Cursor::new(bytes);
        let version = cursor.u8()?;
        if version != FRAME_VERSION {
            return Err(AccessError::protocol("unsupported frame version"));
        }
        let kind = FrameType::from_wire(cursor.u8()?)
            .ok_or_else(|| AccessError::protocol("unknown frame type"))?;
        let flags = cursor.u16()?;
        let message_id = cursor.u64()?;
        let seq = cursor.u64()?;
        let deadline_unix_ms = cursor.u64()?;
        let error_code = cursor.u32()?;
        let channel = cursor.string16()?;
        let correlation = cursor.bytes16()?.to_vec();
        let body = cursor.bytes32()?.to_vec();
        if cursor.remaining() != 0 {
            return Err(AccessError::protocol("frame has trailing bytes"));
        }
        Ok(Self {
            kind: Some(kind),
            flags,
            message_id,
            seq,
            deadline_unix_ms,
            error_code,
            channel,
            correlation,
            body,
        })
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.position)
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], AccessError> {
        let end = self
            .position
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| AccessError::protocol("truncated frame"))?;
        let slice = &self.bytes[self.position..end];
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, AccessError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, AccessError> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, AccessError> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, AccessError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_be_bytes(array))
    }

    fn bytes16(&mut self) -> Result<&'a [u8], AccessError> {
        let length = usize::from(self.u16()?);
        self.take(length)
    }

    fn string16(&mut self) -> Result<String, AccessError> {
        let bytes = self.bytes16()?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| AccessError::protocol("frame channel is not UTF-8"))
    }

    fn bytes32(&mut self) -> Result<&'a [u8], AccessError> {
        let length = usize::try_from(self.u32()?)
            .map_err(|_| AccessError::protocol("frame body is too long"))?;
        self.take(length)
    }
}

/// Connection settings for the Device WebSocket transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsSettings {
    /// Absolute `ws://` or `wss://` endpoint including [`WS_PATH`].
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
    /// becomes `wss` on the same host and port with [`WS_PATH`].
    pub fn from_access_url(access: &Url) -> Result<Self, AccessError> {
        let host = access
            .host_str()
            .ok_or_else(|| AccessError::protocol("Access URL has no host"))?;
        if access.username() != "" || access.password().is_some() {
            return Err(AccessError::protocol(
                "Access URL must not carry credentials",
            ));
        }
        let scheme = match access.scheme() {
            "https" => "wss",
            "http" => "ws",
            other => {
                return Err(AccessError::protocol(format!(
                    "unsupported Access URL scheme {other}"
                )))
            }
        };
        let authority = match access.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        let endpoint = Url::parse(&format!("{scheme}://{authority}{WS_PATH}"))
            .map_err(|_| AccessError::protocol("invalid WebSocket endpoint"))?;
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
    /// the path is always normalized to [`WS_PATH`].
    pub fn parse(value: &str) -> Result<Self, AccessError> {
        let mut url =
            Url::parse(value).map_err(|_| AccessError::protocol("invalid WebSocket endpoint"))?;
        if url.username() != "" || url.password().is_some() {
            return Err(AccessError::protocol(
                "WebSocket URL must not carry credentials",
            ));
        }
        let scheme = match url.scheme() {
            "wss" | "https" => "wss",
            "ws" | "http" => "ws",
            _ => return Err(AccessError::protocol("unsupported WebSocket URL scheme")),
        };
        if url.host_str().is_none() {
            return Err(AccessError::protocol("WebSocket URL has no host"));
        }
        url.set_scheme(scheme)
            .map_err(|_| AccessError::protocol("invalid WebSocket scheme"))?;
        url.set_path(WS_PATH);
        url.set_query(None);
        url.set_fragment(None);
        Ok(Self {
            endpoint: url,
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

    /// Present a fresh permit every `interval`; the connection owner supplies
    /// the token through a refresh callback.
    #[allow(dead_code)]
    pub fn with_reauth_interval(mut self, interval: Duration) -> Self {
        self.reauth_interval = Some(interval);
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
}

impl RequestLaneClient {
    pub(crate) fn new(client: Arc<DeviceWsClient>) -> Self {
        Self { client }
    }

    pub async fn submit(&self, request: &HostRequest) -> Result<RequestReceipt, AccessError> {
        self.client.submit_request_ws(request).await
    }

    pub async fn read(&self, request_id: &str) -> Result<RequestState, AccessError> {
        self.client.read_request_ws(request_id).await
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
#[derive(Debug)]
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
        detail: &'static str,
    },
}

/// The lane a reply arrived on. It must match the kind of waiter it completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestLane {
    Receipt,
    State,
    HeartbeatAck,
}

struct RequestWaiter {
    generation: u64,
    request_id: String,
    lane: RequestLane,
    sender: oneshot::Sender<Result<RequestLaneReply, AccessError>>,
}

/// Pending durable request-lane calls, keyed by an internal id and matched on
/// connection generation, request id and reply lane. A reply from another
/// generation or for another lane can never complete a waiter.
#[derive(Default)]
struct RequestWaiters {
    entries: Mutex<HashMap<u64, RequestWaiter>>,
    next_id: AtomicU64,
}

struct RequestWaiterGuard<'a> {
    waiters: &'a RequestWaiters,
    id: u64,
}

impl Drop for RequestWaiterGuard<'_> {
    fn drop(&mut self) {
        self.waiters
            .entries
            .lock()
            .expect("request waiters")
            .remove(&self.id);
    }
}

impl RequestWaiters {
    fn register(
        &self,
        generation: u64,
        request_id: &str,
        lane: RequestLane,
    ) -> Result<
        (
            RequestWaiterGuard<'_>,
            oneshot::Receiver<Result<RequestLaneReply, AccessError>>,
        ),
        AccessError,
    > {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        let mut entries = self.entries.lock().expect("request waiters");
        if entries.values().any(|waiter| {
            waiter.generation == generation
                && waiter.lane == lane
                && waiter.request_id == request_id
        }) {
            return Err(AccessError::protocol(
                "duplicate request-lane waiter for the same generation and request",
            ));
        }
        entries.insert(
            id,
            RequestWaiter {
                generation,
                request_id: request_id.to_owned(),
                lane,
                sender,
            },
        );
        drop(entries);
        Ok((RequestWaiterGuard { waiters: self, id }, receiver))
    }

    /// Complete the exact waiter for this generation, request id and lane.
    fn dispatch(
        &self,
        generation: u64,
        lane: RequestLane,
        request_id: &str,
        reply: RequestLaneReply,
    ) {
        let waiter = {
            let mut entries = self.entries.lock().expect("request waiters");
            let found = entries.iter().find_map(|(id, waiter)| {
                (waiter.generation == generation
                    && waiter.lane == lane
                    && waiter.request_id == request_id)
                    .then_some(*id)
            });
            found.and_then(|id| entries.remove(&id))
        };
        if let Some(waiter) = waiter {
            let _ = waiter.sender.send(Ok(reply));
        }
    }

    /// Fail every pending call. Callers may retry with the same request id; the
    /// durable store makes a repeated submission idempotent.
    fn fail_all(&self, failure: &impl Fn() -> AccessError) {
        let entries = std::mem::take(&mut *self.entries.lock().expect("request waiters"));
        for (_, waiter) in entries {
            let _ = waiter.sender.send(Err(failure()));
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
    permit_refresh: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    requests: Arc<RequestWaiters>,
    request_slot: Arc<RequestSlot>,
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
            diagnostics,
            requests: Arc::new(RequestWaiters::default()),
            request_slot: Arc::new(RequestSlot::default()),
        }
    }

    pub(crate) fn with_cloud_session(mut self, id: String) -> Self {
        self.connection_id = format!("session-{id}-{}", crate::util::random_id(6));
        self.session_id = Some(id);
        self
    }

    /// Supply a fresh permit for in-band reauthentication. The transport also
    /// presents it before the current permit expires.
    pub fn with_permit_refresh(
        mut self,
        refresh: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    ) -> Self {
        self.permit_refresh = Some(refresh);
        self
    }

    /// The permit this client presents on the next connect or reauth.
    fn current_token(&self) -> String {
        self.token.lock().expect("ws permit store").clone()
    }

    /// Replace the presented permit after a refresh.
    fn replace_token(&self, token: String) {
        *self.token.lock().expect("ws permit store") = token;
    }

    /// Ask the supplied callback for a fresh permit before reconnecting after
    /// a 4401/4402 close. The presented permit is only replaced when the
    /// callback returns a different, non-empty value, so a stalled renewal
    /// cannot silently loop with the same credential.
    fn refresh_permit(&self) -> bool {
        let Some(refresh) = &self.permit_refresh else {
            return false;
        };
        let Some(token) = refresh().filter(|token| !token.is_empty()) else {
            return false;
        };
        if token == self.current_token() {
            return false;
        }
        self.replace_token(token);
        true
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

    pub fn ready_channel(&self) -> String {
        device_ready_channel(&self.host_id, &self.device_id)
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

    /// Every channel this connection subscribes to before it is usable. The
    /// request reply lanes are installed before any durable call can be
    /// published, so a receipt can never race its subscription.
    ///
    /// The frame flags are part of the wire contract: Access accepts only
    /// `FLAG_RELIABLE` or `FLAG_BEST_EFFORT` (zero). Reliability is a property
    /// of the channel name, so the live lane subscribes without the bit.
    fn subscription_channels(&self) -> Vec<(String, u16)> {
        vec![
            (self.event_channel(), FLAG_RELIABLE),
            (self.notice_channel(), FLAG_RELIABLE),
            (self.reply_channel(), FLAG_RELIABLE),
            (self.receipt_channel(), FLAG_RELIABLE),
            (self.state_channel(), FLAG_RELIABLE),
            (self.heartbeat_ack_channel(), FLAG_RELIABLE),
            (self.live_channel(), FLAG_BEST_EFFORT),
        ]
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
        let RequestLaneReply::Receipt(receipt) = reply else {
            return Err(AccessError::protocol(
                "request lane returned the wrong reply kind for a submission",
            ));
        };
        if receipt.request_id != request.request_id {
            return Err(AccessError::protocol("request receipt identity mismatch"));
        }
        if receipt.status == whalerein_proto::OnlineStatus::Rejected as i32 {
            return Err(AccessError {
                reason: "Access rejected the command request".to_owned(),
                status: Some(403),
                code: Some(whalerein_proto::ErrorCode::Forbidden),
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
            RequestLaneReply::Failure { terminal, detail } => {
                return Err(reply_failure(terminal, detail))
            }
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
            RequestLaneReply::Failure { terminal, detail } => Err(reply_failure(terminal, detail)),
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
                } => {
                    if reason == "permit_expired" {
                        let refreshed = self.refresh_permit();
                        let Some(next) = next_permit_rejection(permit_rejections, refreshed) else {
                            return Err(AccessError {
                                code: Some(whalerein_proto::ErrorCode::Unauthorized),
                                ..AccessError::protocol(
                                    "Access repeatedly rejected the Device permit",
                                )
                            });
                        };
                        permit_rejections = next;
                    } else {
                        permit_rejections = 0;
                    }
                    self.request_slot.clear();
                    self.requests.fail_all(&|| {
                        AccessError::transport("the WebSocket request lane disconnected")
                    });
                    on_state(WsConnectionEvent::Disconnected);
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
                    tokio::time::sleep(delay).await;
                    attempt = attempt.saturating_add(1);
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
        let socket = match self.connect(request).await {
            Ok(socket) => socket,
            Err(error) if is_credential_rejection(&error) => return Outcome::Terminal(error),
            Err(error) => {
                return disconnected_from(&error);
            }
        };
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
        // Advertise this connection's receive limits before any Access frame
        // can be routed back to the new session.
        let advertisement = match self.settings.budget.advertisement(*generation) {
            Ok(advertisement) => advertisement,
            Err(_) => {
                return Outcome::Terminal(AccessError::protocol("invalid receive advertisement"))
            }
        };
        let ready = Frame {
            kind: Some(FrameType::Publish),
            flags: FLAG_RELIABLE,
            channel: self.ready_channel(),
            body: advertisement.encode_to_vec(),
            ..Frame::default()
        };
        if let Err(_error) = self.send_frame(&mut sink, ready).await {
            return disconnected_from(&AccessError::transport("WebSocket ready publish failed"));
        }
        for (channel, flags) in self.subscription_channels() {
            let subscribe = Frame {
                kind: Some(FrameType::Subscribe),
                flags,
                message_id: next_message_id(),
                channel,
                ..Frame::default()
            };
            if self.send_frame(&mut sink, subscribe).await.is_err() {
                return disconnected_from(&AccessError::transport("WebSocket subscribe failed"));
            }
        }
        // Confirm the subscriptions with one immediate round trip. A PONG
        // proves Access processed every preceding SUBSCRIBE on the same
        // ordered connection, so a query can never race its reply channel.
        if self
            .send_frame(&mut sink, Frame::new(FrameType::Ping))
            .await
            .is_err()
        {
            return disconnected_from(&AccessError::transport("WebSocket ping failed"));
        }
        let mut ping = tokio::time::interval_at(
            tokio::time::Instant::now() + self.settings.ping_interval,
            self.settings.ping_interval,
        );
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut reauth = self.settings.reauth_interval.map(|interval| {
            let mut timer =
                tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            timer
        });
        let mut subscribed = false;
        let mut dedupe = Deliveries::default();
        loop {
            if should_stop() {
                let close = Frame::new(FrameType::Close);
                let _ = self.send_frame(&mut sink, close).await;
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
            tokio::select! {
                incoming = stream.next() => {
                    let Some(incoming) = incoming else {
                        return disconnected_from(&AccessError::transport("WebSocket closed"));
                    };
                    let message = match incoming {
                        Ok(message) => message,
                        Err(error) => return disconnected_from(&ws_error(&error)),
                    };
                    match message {
                        WsMessage::Binary(bytes) => {
                            let frame = match Frame::decode(&bytes) {
                                Ok(frame) => frame,
                                Err(error) => {
                                    return Outcome::Terminal(error);
                                }
                            };
                            match self.handle_frame(
                                frame,
                                *generation,
                                on_event,
                                on_live,
                                on_notice,
                                on_reply,
                                &mut sink,
                                &mut dedupe,
                                &mut subscribed,
                                on_state,
                            ).await {
                                FrameOutcome::Continue => {}
                                FrameOutcome::Stop => {
                                    let _ = sink.close().await;
                                    return Outcome::Stopped;
                                }
                                FrameOutcome::Terminal(error) => return Outcome::Terminal(error),
                                FrameOutcome::Disconnected(error) => return disconnected_from(&error),
                            }
                        }
                        WsMessage::Ping(payload) => {
                            if write_message(&mut sink, WsMessage::Pong(payload), WRITE_TIMEOUT).await.is_err() {
                                return disconnected_from(&AccessError::transport("WebSocket pong failed"));
                            }
                        }
                        WsMessage::Close(frame) => {
                            return close_outcome(frame);
                        }
                        _ => {}
                    }
                }
                outbound = out_rx.recv() => {
                    if let Some(frame) = outbound {
                        if self.send_frame(&mut sink, frame).await.is_err() {
                            return disconnected_from(&AccessError::transport("WebSocket publish failed"));
                        }
                    }
                }
                _ = ping.tick() => {
                    let frame = Frame::new(FrameType::Ping);
                    if self.send_frame(&mut sink, frame).await.is_err() {
                        return disconnected_from(&AccessError::transport("WebSocket ping failed"));
                    }
                }
                _ = reauth_due => {
                    let Some(refresh) = &self.permit_refresh else { continue };
                    let Some(token) = refresh().filter(|token| !token.is_empty()) else { continue };
                    if token == self.current_token() {
                        continue;
                    }
                    self.replace_token(token.clone());
                    let frame = Frame {
                        kind: Some(FrameType::Reauth),
                        body: token.into_bytes(),
                        ..Frame::default()
                    };
                    if self.send_frame(&mut sink, frame).await.is_err() {
                        return disconnected_from(&AccessError::transport("WebSocket reauth failed"));
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_frame<E, L, N, R, G>(
        &self,
        frame: Frame,
        generation: u64,
        on_event: &mut E,
        on_live: &mut L,
        on_notice: &mut N,
        on_reply: &mut R,
        sink: &mut Sink,
        dedupe: &mut Deliveries,
        subscribed: &mut bool,
        on_state: &mut G,
    ) -> FrameOutcome
    where
        E: FnMut(&EventEnvelope) -> bool,
        L: FnMut(&EventEnvelope) -> bool,
        N: FnMut(&RequestStateNotice) -> bool,
        R: FnMut(QueryReply) -> bool,
        G: FnMut(WsConnectionEvent),
    {
        match frame.kind {
            Some(FrameType::Deliver) => {
                let reliable = frame.flags & FLAG_RELIABLE != 0;
                if reliable && !dedupe.first_delivery(frame.message_id) {
                    let ack = Frame {
                        kind: Some(FrameType::Ack),
                        message_id: frame.message_id,
                        ..Frame::default()
                    };
                    let _ = self.send_frame(sink, ack).await;
                    return FrameOutcome::Continue;
                }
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
                        Err(_) => {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "invalid WebSocket event envelope",
                            ))
                        }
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
                        Err(_) => {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "invalid WebSocket live envelope",
                            ))
                        }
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
                                return FrameOutcome::Terminal(AccessError::protocol(
                                    "invalid WebSocket result notice",
                                ));
                            }
                            on_notice(&notice)
                        }
                        Err(_) => {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "invalid WebSocket result notice",
                            ))
                        }
                    }
                } else if frame.channel == self.reply_channel() {
                    let result = match HostResult::decode(frame.body.as_slice()) {
                        Ok(result) => result,
                        Err(_) => {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "invalid WebSocket query reply",
                            ))
                        }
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
                        return FrameOutcome::Terminal(AccessError::protocol(
                            "WebSocket query reply correlation does not match its request",
                        ));
                    }
                    if frame.deadline_unix_ms != 0
                        && frame.deadline_unix_ms <= crate::util::now_unix_ms() as u64
                    {
                        // An already expired delivery can never complete a
                        // waiter.
                        return FrameOutcome::Continue;
                    }
                    let reply = QueryReply {
                        result,
                        connection_generation: generation,
                    };
                    on_reply(reply)
                } else if frame.channel == self.receipt_channel() {
                    let receipt = match RequestReceipt::decode(frame.body.as_slice()) {
                        Ok(receipt) => receipt,
                        Err(_) => {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "invalid WebSocket request receipt",
                            ))
                        }
                    };
                    if frame.correlation.is_empty()
                        || frame.correlation != receipt.request_id.as_bytes()
                    {
                        return FrameOutcome::Terminal(AccessError::protocol(
                            "WebSocket request receipt correlation does not match its request",
                        ));
                    }
                    let request_id = receipt.request_id.clone();
                    self.requests.dispatch(
                        generation,
                        RequestLane::Receipt,
                        &request_id,
                        RequestLaneReply::Receipt(receipt),
                    );
                    true
                } else if frame.channel == self.state_channel() {
                    if frame.error_code != 0 {
                        let Ok(request_id) = std::str::from_utf8(frame.correlation.as_slice())
                        else {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "WebSocket request state status correlation is not a request id",
                            ));
                        };
                        if request_id.is_empty() {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "empty WebSocket request state status correlation",
                            ));
                        }
                        let reply =
                            status_reply(frame.error_code).unwrap_or(RequestLaneReply::Failure {
                                terminal: true,
                                detail: "Access reported a request state status",
                            });
                        self.requests
                            .dispatch(generation, RequestLane::State, request_id, reply);
                        return FrameOutcome::Continue;
                    }
                    let state = match RequestState::decode(frame.body.as_slice()) {
                        Ok(state) => state,
                        Err(_) => {
                            return FrameOutcome::Terminal(AccessError::protocol(
                                "invalid WebSocket request state",
                            ))
                        }
                    };
                    if frame.correlation.is_empty()
                        || frame.correlation != state.request_id.as_bytes()
                    {
                        return FrameOutcome::Terminal(AccessError::protocol(
                            "WebSocket request state correlation does not match its request",
                        ));
                    }
                    let request_id = state.request_id.clone();
                    self.requests.dispatch(
                        generation,
                        RequestLane::State,
                        &request_id,
                        RequestLaneReply::State(state),
                    );
                    true
                } else if frame.channel == self.heartbeat_ack_channel() {
                    let Ok(request_id) = std::str::from_utf8(frame.correlation.as_slice()) else {
                        return FrameOutcome::Terminal(AccessError::protocol(
                            "WebSocket heartbeat acknowledgement correlation is not a request id",
                        ));
                    };
                    if request_id.is_empty() {
                        return FrameOutcome::Terminal(AccessError::protocol(
                            "empty WebSocket heartbeat acknowledgement correlation",
                        ));
                    }
                    let reply = match status_reply(frame.error_code) {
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
            Some(FrameType::Pong) => {
                if !*subscribed {
                    *subscribed = true;
                    self.diagnostics.record(DiagnosticKind::WsSubscribed);
                    on_state(WsConnectionEvent::Subscribed { generation });
                }
                FrameOutcome::Continue
            }
            Some(FrameType::Close) => match frame.error_code {
                4403 => FrameOutcome::Terminal(AccessError {
                    reason: "session_revoked".to_owned(),
                    code: Some(whalerein_proto::ErrorCode::Unauthorized),
                    ..AccessError::protocol("Access revoked the Device session")
                }),
                4401 | 4402 => {
                    FrameOutcome::Disconnected(AccessError::transport("the Device permit expired"))
                }
                4408 => FrameOutcome::Disconnected(AccessError::transport(
                    "Access disconnected a slow consumer",
                )),
                _ => FrameOutcome::Disconnected(AccessError::transport(
                    "Access closed the WebSocket session",
                )),
            },
            Some(FrameType::Ping) => {
                let pong = Frame::new(FrameType::Pong);
                if self.send_frame(sink, pong).await.is_err() {
                    return FrameOutcome::Disconnected(AccessError::transport(
                        "WebSocket pong failed",
                    ));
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
        let mut request = self
            .settings
            .endpoint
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
    ) -> Result<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, AccessError> {
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME_BYTES))
            .max_frame_size(Some(MAX_FRAME_BYTES));
        // Bound the whole upgrade so a hung TCP connect or TLS handshake turns
        // into a retryable error instead of an indefinitely pending future.
        let handshake = async {
            if self.settings.secure() {
                let connector = Connector::Rustls(self.settings.client_config()?);
                connect_async_tls_with_config(request, Some(config), false, Some(connector))
                    .await
                    .map(|(socket, _)| socket)
                    .map_err(|error| handshake_error(&error))
            } else {
                connect_async(request)
                    .await
                    .map(|(socket, _)| socket)
                    .map_err(|error| handshake_error(&error))
            }
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, handshake).await {
            Ok(result) => result,
            Err(_) => Err(AccessError::wait_timeout("WebSocket connect timed out")),
        }
    }
}

/// Map an Access reply status to the client error taxonomy: retryable statuses
/// stay transport errors, every other status is terminal for that request.
fn reply_failure(terminal: bool, detail: &'static str) -> AccessError {
    if terminal {
        AccessError::protocol(detail)
    } else {
        AccessError::transport("the WebSocket request lane is temporarily unavailable")
    }
}

/// Turn a non-zero Access reply status into a lane failure. Zero means the
/// frame carries a payload instead.
fn status_reply(error_code: u32) -> Option<RequestLaneReply> {
    (error_code != 0).then_some(RequestLaneReply::Failure {
        terminal: error_code != REPLY_RETRYABLE,
        detail: "Access reported a request lane status",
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
    },
    Terminal(AccessError),
}

enum FrameOutcome {
    Continue,
    Stop,
    Disconnected(AccessError),
    Terminal(AccessError),
}

/// Reliable-delivery de-duplication with a bounded window.
#[derive(Default)]
struct Deliveries {
    seen: Mutex<HashMap<u64, Instant>>,
}

impl Deliveries {
    /// Record a delivery. Repeated message ids inside the window are ignored.
    fn first_delivery(&self, message_id: u64) -> bool {
        if message_id == 0 {
            return true;
        }
        let mut seen = self.seen.lock().expect("ws delivery registry");
        let now = Instant::now();
        seen.retain(|_, at| now.duration_since(*at) <= DEDUPE_WINDOW);
        if seen.contains_key(&message_id) {
            return false;
        }
        if seen.len() >= DEDUPE_CAPACITY {
            // Evict the oldest entry, never the whole window: clearing it
            // would let an already handled id execute again under load.
            if let Some(oldest) = seen.iter().min_by_key(|(_, at)| **at).map(|(id, _)| *id) {
                seen.remove(&oldest);
            }
        }
        seen.insert(message_id, now);
        true
    }
}

fn next_message_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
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

fn handshake_error(error: &tokio_tungstenite::tungstenite::Error) -> AccessError {
    use tokio_tungstenite::tungstenite::Error;
    match error {
        Error::Http(response) => match response.status().as_u16() {
            401 | 403 => AccessError {
                code: Some(whalerein_proto::ErrorCode::Unauthorized),
                ..AccessError::protocol("Access rejected the Device credential")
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

fn close_outcome(frame: Option<CloseFrame>) -> Outcome {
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
        },
        Some(CloseCode::Library(4408)) => Outcome::Disconnected {
            reason: "slow_consumer",
            reason_code: 0,
            bytes: 0,
            limit: 0,
        },
        Some(_) => Outcome::Disconnected {
            reason: "server_disconnect",
            reason_code: 0,
            bytes: 0,
            limit: 0,
        },
        None => Outcome::Disconnected {
            reason: "transport_closed",
            reason_code: -1,
            bytes: 0,
            limit: 0,
        },
    }
}

fn disconnected_from(error: &AccessError) -> Outcome {
    let (reason, reason_code) = match error.kind {
        super::AccessErrorKind::Timeout | super::AccessErrorKind::WaitTimeout => ("timeout", -1),
        super::AccessErrorKind::Transport => ("io_error", -1),
        _ => ("transport_closed", -1),
    };
    Outcome::Disconnected {
        reason,
        reason_code,
        bytes: 0,
        limit: 0,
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

pub fn device_ready_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/ready")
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(!reply_failure(true, "terminal").is_retryable_transport());
        assert!(reply_failure(false, "retryable").is_retryable_transport());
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
        assert!(matches!(close_outcome(close(4403)), Outcome::Terminal(_)));
        for code in [4401u16, 4402, 4408, 1006] {
            match close_outcome(close(code)) {
                Outcome::Disconnected { .. } => {}
                _ => panic!("close {code} was terminal"),
            }
        }
        let permit = close_outcome(close(4401));
        match permit {
            Outcome::Disconnected { reason, .. } => assert_eq!(reason, "permit_expired"),
            _ => panic!("permit expiry must be retryable"),
        }
        let slow = close_outcome(close(4408));
        match slow {
            Outcome::Disconnected { reason, .. } => assert_eq!(reason, "slow_consumer"),
            _ => panic!("slow consumer must be retryable"),
        }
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

    #[test]
    fn deliveries_never_clear_the_whole_window() {
        let deliveries = Deliveries::default();
        for id in 1..=(DEDUPE_CAPACITY as u64 + 8) {
            assert!(deliveries.first_delivery(id));
        }
        assert!(!deliveries.first_delivery(DEDUPE_CAPACITY as u64 + 8));
        assert!(!deliveries.seen.lock().expect("seen").is_empty());
        assert!(deliveries.seen.lock().expect("seen").len() <= DEDUPE_CAPACITY);
        // The oldest ids may be evicted, but the newest stay remembered.
        assert!(deliveries.first_delivery(1));
    }

    fn test_settings() -> WsSettings {
        WsSettings::parse("wss://access.test/v1/ws").expect("settings")
    }

    // The frame header is part of the wire contract: Access accepts only the
    // reliable bit and zero, so a subscription must never carry another flag.
    #[test]
    fn subscriptions_use_only_contract_frame_flags() {
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "token",
            Arc::default(),
        );
        for (channel, flags) in client.subscription_channels() {
            assert!(
                flags & !FLAG_RELIABLE == 0,
                "{channel} subscribed with reserved flags {flags:#x}"
            );
        }
    }

    #[test]
    fn request_reply_lanes_are_subscribed_before_any_call() {
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "token",
            Arc::default(),
        );
        let channels = client.subscription_channels();
        for channel in [
            device_receipt_channel("host", "device"),
            device_state_channel("host", "device"),
            device_heartbeat_ack_channel("host", "device"),
        ] {
            assert!(
                channels
                    .iter()
                    .any(|(name, flags)| name == &channel && *flags == FLAG_RELIABLE),
                "reply lane {channel} is not subscribed reliably"
            );
        }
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
    async fn submit_request_ws_maps_a_rejected_receipt_to_a_forbidden_error() {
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
    fn duplicate_waiters_for_the_same_lane_are_rejected() {
        let waiters = RequestWaiters::default();
        let first = waiters.register(3, "req-1", RequestLane::Receipt);
        assert!(first.is_ok());
        let duplicate = waiters.register(3, "req-1", RequestLane::Receipt);
        match duplicate {
            Err(error) => assert_eq!(error.kind, super::super::AccessErrorKind::Protocol),
            Ok(_) => panic!("a duplicate (generation, request, lane) must be rejected"),
        }
        // A different lane or generation is a distinct call and stays legal.
        assert!(waiters.register(3, "req-1", RequestLane::State).is_ok());
        assert!(waiters.register(4, "req-1", RequestLane::Receipt).is_ok());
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

    #[test]
    fn permit_refresh_replaces_the_presented_token() {
        let client = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "stale",
            Arc::default(),
        );
        assert!(!client.refresh_permit(), "no callback changed the token");
        assert_eq!(
            client.current_token(),
            "stale",
            "no callback kept the token"
        );
        let refreshed = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "stale",
            Arc::default(),
        )
        .with_permit_refresh(Arc::new(|| Some("fresh".to_owned())));
        assert!(
            refreshed.refresh_permit(),
            "a fresh permit was not replaced"
        );
        assert_eq!(refreshed.current_token(), "fresh");
        assert!(
            !refreshed.refresh_permit(),
            "an unchanged permit must not be re-sent"
        );
        let empty = DeviceWsClient::with_diagnostics(
            test_settings(),
            "host",
            "device",
            "stale",
            Arc::default(),
        )
        .with_permit_refresh(Arc::new(|| Some(String::new())));
        assert!(!empty.refresh_permit());
        assert_eq!(
            empty.current_token(),
            "stale",
            "an empty permit replaced a live one"
        );
    }
}
