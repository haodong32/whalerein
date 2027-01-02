//! Device WebSocket connection: settings, handshake, run loop and reconnect.
//!
//! The long-lived connection reconnects with backoff until the stop predicate
//! returns true.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::{client_async_tls_with_config, Connector, MaybeTlsStream};
use url::Url;
use whalerein_endpoint::EndpointError;
use whalerein_proto::{
    EventEnvelope, HostRequest, HostResult, RequestReceipt, RequestState, RequestStateNotice,
};

use super::frame::{
    ack_for, ack_target_for_undecodable, Frame, FrameType, FLAG_RELIABLE, MAX_FRAME_BYTES,
};
use super::lanes::{
    device_command_channel, device_event_channel, device_heartbeat_ack_channel,
    device_heartbeat_channel, device_live_channel, device_notice_channel, device_query_channel,
    device_read_channel, device_receipt_channel, device_reply_channel, device_state_channel,
    presence_channel, reply_failure, status_reply_with, LaneHint, PublisherSlot, QueryPublisher,
    QueryReply, Recycle, RequestHandle, RequestLane, RequestLaneReply, RequestSlot, RequestWaiters,
};
use super::WRITE_TIMEOUT;
use crate::access::transport::{self, TransportBudget};
use crate::access::AccessError;
use crate::diagnostics::journal::{DiagnosticKind, Diagnostics};

/// The one accepted subprotocol version.
pub const WS_SUBPROTOCOL: &str = "whalerein.v1";

/// Optional upgrade response header carrying the bound Host's initial presence
/// (`"1"` online, `"0"` offline) on the 101 response.
pub(super) const HOST_ONLINE_HEADER: &str = "x-whalerein-host-online";

/// Bounded pong deadline after a platform connectivity change (`network_restored`)
/// probes a live WebSocket for a half-open TCP drop. Staging round trips are
/// about 250-300ms, so 1.5s covers several RTTs of jitter while letting a dead
/// socket switch to the reconnect path promptly.
pub(super) const CONNECTIVITY_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);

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
pub(super) fn idle_timeout(ping_interval: Duration) -> Duration {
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
pub(super) fn read_timeout(ping_interval: Duration) -> Duration {
    ping_interval.saturating_mul(3)
}

/// Reauthentication cadence. A permit lives at most five minutes, so a fresh
/// permit is presented well before it expires.
pub const DEFAULT_REAUTH_INTERVAL: Duration = Duration::from_secs(120);

pub const BACKOFF_BASE: Duration = Duration::from_millis(500);

pub const BACKOFF_CAP: Duration = Duration::from_secs(30);

/// Upper bound for the TCP + TLS + WebSocket upgrade handshake.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// RFC 8305 stagger between address attempts: after this delay the next
/// address family starts connecting even if the previous attempt is still
/// pending, so a black-holed IPv6 address cannot stall an IPv4-reachable peer.
pub(super) const CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// A connection must stay usable this long before it resets reconnect backoff.
/// A peer that accepts and immediately closes (1012/4408/EOF) keeps escalating
/// instead of being retried at the base delay forever.
pub const STABLE_CONNECTION: Duration = Duration::from_secs(30);

/// A healthy post-handshake pong or reliable ACK may reset backoff earlier, but
/// never inside this minimum window.
pub const STABLE_HEALTHY_MIN: Duration = Duration::from_secs(5);

/// Upper bound for one durable request-lane submission or authoritative read.
pub(super) const REQUEST_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Client-lease heartbeats are short and idempotent.
pub(super) const HEARTBEAT_RPC_TIMEOUT: Duration = Duration::from_secs(2);

/// Connection settings for the Device WebSocket transport.
#[derive(Debug, Clone)]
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
    /// Shared TLS configuration supplied by `Core`. Reusing it keeps the
    /// rustls in-memory session cache alive across reconnects, so a redial can
    /// resume the previous TLS 1.3 session instead of a full handshake.
    pub(crate) tls: Option<Arc<rustls::ClientConfig>>,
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
            tls: None,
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
            tls: None,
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

    pub(crate) fn with_client_config(mut self, tls: Arc<rustls::ClientConfig>) -> Self {
        self.tls = Some(tls);
        self
    }

    pub(super) fn client_config(&self) -> Result<Arc<rustls::ClientConfig>, AccessError> {
        self.tls.clone().map_or_else(
            || {
                crate::access::tls::client_config(
                    self.ca_pem.as_deref(),
                    self.platform_roots.as_deref(),
                    &[],
                )
            },
            Ok,
        )
    }

    /// True when the endpoint requires TLS.
    pub(crate) fn secure(&self) -> bool {
        self.endpoint.scheme() == "wss"
    }
}

/// Map one shared endpoint rejection into the Access URL error vocabulary.
pub(super) fn access_url_error(error: EndpointError) -> AccessError {
    AccessError::protocol(match error {
        EndpointError::MissingHost => "Access URL has no host",
        EndpointError::Credentials => "Access URL must not carry credentials",
        EndpointError::ZeroPort => "Access URL port must not be zero",
        EndpointError::UnsupportedScheme => "unsupported Access URL scheme",
        _ => "invalid Access URL",
    })
}

/// Map one shared endpoint rejection into the WebSocket endpoint vocabulary.
pub(super) fn websocket_endpoint_error(error: EndpointError) -> AccessError {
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

/// Consecutive 4401/4402 disconnects tolerated before the client fails closed.
pub(super) const MAX_PERMIT_REJECTIONS: u32 = 3;

/// Consecutive HTTP 404/405/426 upgrades tolerated before the client stops
/// retrying. A rolling deploy can briefly route to an old Access node or an
/// ingress that does not serve `/v1/ws` yet, so one refused upgrade is not
/// evidence that this build speaks the wrong protocol; three in a row are.
pub(super) const MAX_ENDPOINT_REFUSALS: u32 = 3;

/// The WebSocket layer starts a renewal when one third of the permit TTL is
/// left. The shared account policy may still consider the permit fresh at that
/// instant (its lead is capped), so the WS layer retries on this cadence until
/// a newly minted permit is observed.
pub(super) const PERMIT_RENEW_TTL_DIVISOR: u64 = 3;

pub(super) const PERMIT_RENEW_RETRY: Duration = Duration::from_secs(10);

/// Upper bound for one asynchronous renewal attempt. A stuck SecretStore or
/// Cloud call must not keep the connection without a fresh permit forever.
pub(super) const PERMIT_RENEW_TIMEOUT: Duration = Duration::from_secs(8);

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
pub(super) fn permit_renew_delay(expires_at: u64, now: u64) -> Duration {
    let ttl = expires_at.saturating_sub(now);
    let lead = (ttl / PERMIT_RENEW_TTL_DIVISOR).max(1);
    Duration::from_secs(expires_at.saturating_sub(lead).saturating_sub(now).max(1))
}

/// Effective periodic REAUTH cadence, clamped to half the remaining permit TTL
/// (minimum 1 second) when a permit expiry is known.
pub(super) fn reauth_interval(
    configured: Option<Duration>,
    permit_expiry: Option<u64>,
    now_secs: u64,
) -> Option<Duration> {
    match (configured, permit_expiry) {
        (Some(configured), Some(expires)) => {
            let half_ttl = (expires.saturating_sub(now_secs) / 2).max(1);
            Some(configured.min(Duration::from_secs(half_ttl)))
        }
        (configured, _) => configured,
    }
}

fn new_reauth_timer(interval: Duration) -> tokio::time::Interval {
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

/// Decide what to do after a permit rejection. Returns the new consecutive
/// rejection count when a reconnect may proceed with a fresh permit, or `None`
/// when the client must fail closed: no fresh permit is available, or Access
/// has rejected every refreshed permit too many times in a row.
pub(super) fn next_permit_rejection(rejections: u32, refreshed: bool) -> Option<u32> {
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
pub(super) fn next_endpoint_refusal(refusals: u32) -> Option<u32> {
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
    pub(super) connection_id: String,
    pub(super) session_id: Option<String>,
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
    pub(super) requests: Arc<RequestWaiters>,
    pub(super) request_slot: Arc<RequestSlot>,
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
    pub(super) fn current_token(&self) -> String {
        self.token.lock().expect("ws permit store").clone()
    }

    pub(super) fn permit_expiry(&self) -> Option<u64> {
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
    pub(super) fn replace_token(&self, token: String) {
        *self.token.lock().expect("ws permit store") = token;
        self.permit_renewed
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn permit_was_renewed(&self) -> bool {
        self.permit_renewed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn note_connection_stable(&self) {
        self.permit_renewed
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Ask the asynchronous source for the stored permit. Returns `Fresh` with
    /// a newly presented value, `Pending` when the stored permit equals the one
    /// already presented (the shared policy has not minted yet), or `Rejected`
    /// when the Cloud session can no longer mint a permit.
    pub(super) async fn refresh_permit(&self) -> PermitRefresh {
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

    pub(super) fn request_handle(&self) -> Result<Arc<RequestHandle>, AccessError> {
        self.request_slot
            .get()
            .ok_or_else(|| AccessError::transport("the WebSocket request lane is not connected"))
    }

    /// One durable request-lane call: register the waiter, publish the frame,
    /// and wait for the reply on the matching reply lane.
    pub(super) async fn request_lane_call(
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
        let mut reauth = reauth_interval(self.settings.reauth_interval, permit_expiry, now_secs)
            .map(new_reauth_timer);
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
                            let prev_expiry = self.permit_expiry();
                            let changed = !token.is_empty() && token != self.current_token();
                            if expires_at > 0 {
                                self.set_permit_expiry(expires_at);
                            } else if changed {
                                *self.permit_expires_at.lock().expect("ws permit expiry") = None;
                            }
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
                            // not minted yet: keep the bounded retry cadence
                            // without resetting the periodic REAUTH timer (which
                            // would otherwise starve REAUTH every 10s).
                            // A new permit or updated expiry arms the next
                            // TTL/3 schedule and rebuilds REAUTH so a
                            // near-expiry initial permit never locks REAUTH to
                            // a 1s loop.
                            let now = crate::util::now_unix_ms() as u64 / 1_000;
                            if changed || self.permit_expiry() != prev_expiry {
                                reauth = reauth_interval(
                                    self.settings.reauth_interval,
                                    self.permit_expiry(),
                                    now,
                                )
                                .map(new_reauth_timer);
                            }
                            renew_at = Some(
                                tokio::time::Instant::now()
                                    + if changed {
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
    pub(super) async fn handle_frame<E, L, N, R>(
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

    pub(super) fn authenticated_request(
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
            let host = self
                .settings
                .endpoint
                .host_str()
                .ok_or_else(|| AccessError::protocol("WebSocket URL has no host"))?;
            let port = self
                .settings
                .endpoint
                .port_or_known_default()
                .ok_or_else(|| AccessError::protocol("WebSocket URL has no port"))?;
            let addresses: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
                .await
                .map_err(|_| AccessError::transport("WebSocket DNS resolution failed"))?
                .collect();
            if addresses.is_empty() {
                return Err(AccessError::transport(
                    "WebSocket endpoint resolved to no addresses",
                ));
            }
            let tcp = race_connects(
                happy_eyeballs_addresses(addresses),
                CONNECTION_ATTEMPT_DELAY,
                tokio::net::TcpStream::connect,
            )
            .await
            .map_err(|_| AccessError::transport("WebSocket TCP connect failed"))?;
            tcp.set_nodelay(true)
                .map_err(|_| AccessError::transport("WebSocket TCP setup failed"))?;
            self.diagnostics.record_ws_family(match tcp.peer_addr() {
                Ok(address) if address.is_ipv6() => "v6",
                Ok(_) => "v4",
                Err(_) => "unknown",
            });
            let connector = if self.settings.secure() {
                let tls = self
                    .tls
                    .get_or_try_init(|| async { self.settings.client_config() })
                    .await?
                    .clone();
                Connector::Rustls(tls)
            } else {
                Connector::Plain
            };
            let (socket, response) =
                client_async_tls_with_config(request, tcp, Some(config), Some(connector))
                    .await
                    .map_err(|error| handshake_error(&error))?;
            verify_subprotocol(&response)?;
            Ok((socket, parse_host_online_header(&response)))
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, handshake).await {
            Ok(result) => result,
            Err(_) => Err(AccessError::wait_timeout("WebSocket connect timed out")),
        }
    }
}

pub(super) fn parse_host_online_header<T>(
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

/// Order resolved addresses per RFC 8305: keep the resolver's preferred family
/// first and alternate families so a dual-stack peer is reachable even when one
/// family is black-holed.
pub(super) fn happy_eyeballs_addresses(
    addresses: Vec<std::net::SocketAddr>,
) -> Vec<std::net::SocketAddr> {
    let preferred_v6 = addresses.first().is_some_and(std::net::SocketAddr::is_ipv6);
    let (v6, v4): (Vec<_>, Vec<_>) = addresses
        .into_iter()
        .partition(std::net::SocketAddr::is_ipv6);
    let (first, second) = if preferred_v6 { (v6, v4) } else { (v4, v6) };
    let mut ordered = Vec::with_capacity(first.len() + second.len());
    let mut first = first.into_iter();
    let mut second = second.into_iter();
    loop {
        let mut pushed = false;
        if let Some(address) = first.next() {
            ordered.push(address);
            pushed = true;
        }
        if let Some(address) = second.next() {
            ordered.push(address);
            pushed = true;
        }
        if !pushed {
            break;
        }
    }
    ordered
}

/// Race one connection attempt per address, starting each after a staggered
/// delay and cancelling the rest as soon as one succeeds.
///
/// `connect` is a parameter so tests can prove the stagger without depending on
/// real network topology.
pub(super) async fn race_connects<T, F, Fut>(
    addresses: Vec<std::net::SocketAddr>,
    attempt_delay: Duration,
    connect: F,
) -> std::io::Result<T>
where
    F: Fn(std::net::SocketAddr) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    use futures_util::StreamExt;

    let connect = &connect;
    let mut attempts = futures_util::stream::FuturesUnordered::new();
    for (index, address) in addresses.into_iter().enumerate() {
        attempts.push(async move {
            if index > 0 {
                tokio::time::sleep(attempt_delay.saturating_mul(index as u32)).await;
            }
            connect(address).await
        });
    }
    let mut last_error = None;
    while let Some(result) = attempts.next().await {
        match result {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses to connect")
    }))
}

/// Bounded socket write. A peer that stops reading must not freeze the read
/// loop, pings, reauth or RPC waiters indefinitely; callers treat the error as
/// a disconnect and reconnect.
pub(super) async fn write_message<S>(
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

pub(super) type Sink = futures_util::stream::SplitSink<
    WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    WsMessage,
>;

pub(super) enum Outcome {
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

pub(super) enum FrameOutcome {
    Continue,
    Stop,
    Disconnected(AccessError),
    Terminal(AccessError),
}

/// A session earns a backoff reset only after staying connected, optionally
/// accelerated by a healthy post-handshake pong or reliable ACK.
pub(super) fn session_is_stable(connected_at: tokio::time::Instant, healthy: bool) -> bool {
    let elapsed = connected_at.elapsed();
    elapsed >= STABLE_CONNECTION || (healthy && elapsed >= STABLE_HEALTHY_MIN)
}

pub(super) fn event_representation_error(error: AccessError, detail: &'static str) -> AccessError {
    if error.code == Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible) {
        transport::protocol_incompatible(detail)
    } else {
        AccessError::protocol("invalid WebSocket event envelope")
    }
}

/// An HTTP 401/403 during the handshake rejects the Device credential.
pub(super) fn is_credential_rejection(error: &AccessError) -> bool {
    error.code == Some(whalerein_proto::ErrorCode::Unauthorized)
}

/// A handshake failure this client must not retry forever: the credential was
/// rejected, or the peer did not negotiate the one protocol version this build
/// speaks. Transport failures stay retryable.
pub(super) fn is_terminal_handshake(error: &AccessError) -> bool {
    is_credential_rejection(error)
        || error.code == Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible)
}

/// An upgrade refused because the endpoint is absent: an Access node too old to
/// serve `/v1/ws`, or an ingress in front of one during a rolling deploy.
pub(super) fn is_endpoint_refusal(error: &AccessError) -> bool {
    matches!(error.status, Some(404 | 405 | 426))
}

/// Promote a repeated endpoint refusal into the terminal protocol upgrade
/// error. The message stays actionable for the user instead of surfacing a
/// bare handshake failure.
pub(super) fn endpoint_incompatible(error: &AccessError) -> AccessError {
    AccessError {
        status: error.status,
        code: Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
        ..AccessError::protocol("Access does not serve this WebSocket endpoint; upgrade Access")
    }
}

/// The server must echo the single accepted subprotocol. A missing or different
/// value means this is not a `whalerein.v1` Access endpoint.
pub(super) fn verify_subprotocol<B>(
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

pub(super) fn handshake_error(error: &tokio_tungstenite::tungstenite::Error) -> AccessError {
    use tokio_tungstenite::tungstenite::Error;
    // TLS trust and platform local-network denial are decided from the error
    // chain before the WebSocket-specific mapping, so a self-signed or
    // permission-denied failure stays distinguishable from an outage.
    if crate::access::http::is_certificate_rejection(error) {
        return AccessError::tls_untrusted();
    }
    if crate::access::http::is_network_denial(error) {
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

pub(super) fn ws_error(error: &tokio_tungstenite::tungstenite::Error) -> AccessError {
    handshake_error(error)
}

pub(super) fn close_outcome(frame: Option<CloseFrame>, stable: bool) -> Outcome {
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

pub(super) fn disconnected_from(error: &AccessError, stable: bool) -> Outcome {
    let (reason, reason_code) = match error.kind {
        crate::access::AccessErrorKind::Timeout | crate::access::AccessErrorKind::WaitTimeout => {
            ("timeout", -1)
        }
        crate::access::AccessErrorKind::Transport => ("io_error", -1),
        crate::access::AccessErrorKind::TlsUntrusted => ("tls_untrusted", -1),
        crate::access::AccessErrorKind::NetworkDenied => ("local_network_denied", -1),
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
