//! Outbound WebSocket client for the Host relay.
//!
//! The Host opens one ordered connection and no listener. Access delivers
//! `HostRequest` frames on `host/{host}/request`; this loop routes them and
//! publishes `HostResult` / `HostEvent` frames on the result and event
//! channels. Connection loss is retried with bounded exponential backoff;
//! channel state is cleared so a replacement connection can never revive an
//! old observation.
//!
//! The wire format is shared with Access (`services/access/internal/ws`). This
//! module owns the Host half of that envelope and never inspects an encrypted
//! payload.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use rustls::ClientConfig;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;
use whalerein_proto::{HostReady, HostRequest, HostResult, OnlineStatus, RequestKind};

use crate::observe::logging::{self, LogFields};
use crate::transport::alert_metrics::AlertMetrics;

use super::router::{HostRouter, LiveLane};

/// The subprotocol every client must request.
pub const SUBPROTOCOL: &str = "whalerein.v1";
/// Default hard bound for one frame, matching Access. Shared with the watch
/// event guard, which keeps every sealed event below this bound so the writer
/// never fails to encode a frame that the router accepted.
pub(crate) const MAX_FRAME: usize = 1 << 20;
/// Default URL path of the transport endpoint.
const DEFAULT_PATH: &str = "/v1/ws";
/// A stalled socket must not wedge the writer; the connection reconnects.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// RFC 6455 Ping cadence and idle timeout for half-open TCP detection.
const PING_INTERVAL: Duration = Duration::from_secs(20);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// First reconnect delay and the cap for exponential backoff (matching the
/// Access close-code requirement to reconnect with backoff for 429/4408/4410).
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);
/// A connection that stayed up this long is healthy, so a later loss restarts
/// backoff at the initial delay instead of inheriting flapping delays.
const STABLE_CONNECTION: Duration = Duration::from_secs(30);
/// An unacknowledged reliable publish waits the initial ACK interval plus this
/// many retry intervals before the connection is recycled (Access re-publishes
/// rows without a result).
const MAX_PUBLISH_ATTEMPTS: u32 = 5;
/// The only defined frame flag: a reliable delivery.
const FLAG_RELIABLE: u16 = 1;

// Frame types matching whalerein.v1.WsFrameType.
const TYPE_PUBLISH: u8 = 3;
const TYPE_DELIVER: u8 = 4;
const TYPE_ACK: u8 = 5;

/// Application close code shared with Access: the Host credential was revoked,
/// so retrying is futile. Other Access closes (permit expiry, reauth failure,
/// slow consumer) are transient and reconnect like any other connection loss.
const CLOSE_REVOKED: u16 = 4403;

/// Hard bound on unacknowledged outbound payload bytes. Exceeding it resets
/// the connection instead of growing memory without limit.
const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
/// Bound on session-alert transitions carried across a connection recycle.
///
/// Alerts already accepted by an outbox that is discarded before they reached
/// the wire have no watch baseline to recover from, so the reconnect loop
/// re-publishes them on the replacement connection. The bound matches the
/// outbound queue so a run of failed reconnects cannot grow memory without
/// limit; the oldest transition is dropped first.
const UNDELIVERED_ALERTS_LIMIT: usize = 512;
/// Bounded Host outbound control queue. The production value is the documented
/// 512-frame queue; test-support can lower it so a real transport loop can
/// exercise the overflow reconnect without filling 512 frames first.
const OUTBOUND_CAPACITY: usize = 512;

/// Control outbound queue bound for this connection.
fn outbound_capacity() -> usize {
    #[cfg(feature = "test-support")]
    if let Some(value) = std::env::var("WHALEREIN_HUB_TEST_OUTBOUND_CAPACITY")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
    {
        return value;
    }
    OUTBOUND_CAPACITY
}

/// Unacknowledged-publish byte budget for this connection.
///
/// Production always uses the documented 8 MiB budget; test-support can lower
/// it so the real transport loop can exercise the budget-exhaustion recycle
/// without filling 8 MiB of unacknowledged payloads first.
fn pending_budget() -> usize {
    #[cfg(feature = "test-support")]
    if let Some(value) = std::env::var("WHALEREIN_HUB_TEST_PENDING_BYTES")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
    {
        return value;
    }
    MAX_PENDING_BYTES
}

/// Session alerts accepted by a recycled connection's outbox that still owe a
/// publish on the replacement connection.
#[derive(Default)]
struct UndeliveredAlerts {
    signals: VecDeque<whalerein_proto::SessionAlertSignal>,
    metrics: Option<Arc<AlertMetrics>>,
}

impl UndeliveredAlerts {
    fn with_metrics(metrics: Arc<AlertMetrics>) -> Self {
        Self {
            signals: VecDeque::new(),
            metrics: Some(metrics),
        }
    }

    /// Take every alert still queued in one connection's control outbox, in
    /// order.
    ///
    /// Device watch/catalog events are discarded as before: their clients
    /// resynchronize from the watch baseline. Live previews never enter the
    /// control outbox, so they are discarded with the connection's live lane.
    fn absorb(&mut self, outbox: &mut mpsc::Receiver<super::router::Outbound>) {
        while let Ok(outbound) = outbox.try_recv() {
            if let super::router::Outbound::SessionAlert { signal } = outbound {
                self.push(signal);
            }
        }
    }

    fn push(&mut self, signal: whalerein_proto::SessionAlertSignal) {
        self.push_with_origin(signal, false);
    }

    /// Append one carried transition, counting it as newly carried only when it
    /// did not already come from this buffer. Alerts recovered from the
    /// connection writer's queue keep their original carried disposition.
    fn push_with_origin(
        &mut self,
        signal: whalerein_proto::SessionAlertSignal,
        already_carried: bool,
    ) {
        if self.signals.len() >= UNDELIVERED_ALERTS_LIMIT {
            self.signals.pop_front();
            logging::warn(
                LogFields::new("transport", "undelivered_alert_overflow")
                    .with_error_code("transport_undelivered_alert_overflow"),
                "the carried session-alert buffer is full; dropped the oldest transition",
            );
            if let Some(metrics) = &self.metrics {
                metrics.record_dropped();
            }
        }
        self.signals.push_back(signal);
        if !already_carried {
            if let Some(metrics) = &self.metrics {
                metrics.record_carried();
            }
        }
    }

    /// Put alerts the writer never attempted ahead of the current carry
    /// contents, oldest first, keeping the bounded FIFO.
    ///
    /// Used when the carried-alert replay itself dies: the recovered alerts
    /// were already counted as carried when they first entered this buffer, so
    /// prepending them must not count them again. The bound still holds; an
    /// oldest eviction is counted as dropped like any other overflow.
    fn prepend_already_carried(&mut self, recovered: Vec<whalerein_proto::SessionAlertSignal>) {
        for signal in recovered.into_iter().rev() {
            self.signals.push_front(signal);
        }
        while self.signals.len() > UNDELIVERED_ALERTS_LIMIT {
            self.signals.pop_front();
            logging::warn(
                LogFields::new("transport", "undelivered_alert_overflow")
                    .with_error_code("transport_undelivered_alert_overflow"),
                "the carried session-alert buffer is full; dropped the oldest transition",
            );
            if let Some(metrics) = &self.metrics {
                metrics.record_dropped();
            }
        }
    }

    fn push_front(&mut self, signal: whalerein_proto::SessionAlertSignal) {
        self.signals.push_front(signal);
    }

    fn pop_front(&mut self) -> Option<whalerein_proto::SessionAlertSignal> {
        self.signals.pop_front()
    }

    /// Remove every carried alert and return how many were discarded.
    ///
    /// The caller records the disposition: graceful shutdown counts them as
    /// dropped instead of leaving them ambiguous.
    fn take_all(&mut self) -> usize {
        let count = self.signals.len();
        self.signals.clear();
        count
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.signals.len()
    }
}

/// What the connection writer processed before it stopped.
///
/// The transport loop is the only producer of writer items and assigns each a
/// FIFO index starting at zero. The writer processes them in order, so
/// `written` is how many control items were fully written. When
/// `control_failed` is set, the item at index `written` is the one whose write
/// failed; every later item was never attempted and can safely be carried to a
/// replacement connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WriterExit {
    written: u64,
    control_failed: bool,
}

impl WriterExit {
    /// A writer task that panicked or was cancelled gives no trustworthy write
    /// count, so nothing already handed over is retried (at-most-once).
    fn at_most_once() -> Self {
        Self {
            written: u64::MAX,
            control_failed: false,
        }
    }

    /// First writer-queue index that was not fully written and is safe to
    /// carry. An item whose write failed is ambiguous (it may have reached the
    /// socket), so it stays at-most-once; recovery starts after it. A failure
    /// on the best-effort live lane left every queued control item unattempted.
    fn first_recoverable(&self) -> u64 {
        if self.control_failed {
            self.written.saturating_add(1)
        } else {
            self.written
        }
    }
}

/// One alert handed to the connection writer, with its FIFO index.
#[derive(Clone, Debug)]
struct HandedAlert {
    index: u64,
    signal: whalerein_proto::SessionAlertSignal,
    /// The alert was already part of the transport carry buffer before this
    /// handoff, so recovering it must not count it as newly carried.
    already_carried: bool,
}

/// The writer's control queue plus the alert-handoff ledger.
///
/// Alerts queued behind a failing write have not reached the socket and are
/// recovered from this ledger instead of vanishing with the discarded queue.
/// The ledger is bounded by the writer queue capacity, and every recovered
/// alert still passes through the bounded 512-entry carry buffer.
struct WriterQueue {
    tx: Option<mpsc::Sender<Message>>,
    /// Number of writer items successfully enqueued so far (their indexes).
    sent: u64,
    /// Shared count of control items fully written by `run_writer`.
    written: Arc<AtomicU64>,
    /// Alerts handed to the writer and not yet known written, in FIFO order.
    alerts: VecDeque<HandedAlert>,
}

impl WriterQueue {
    fn new(tx: mpsc::Sender<Message>) -> Self {
        Self {
            tx: Some(tx),
            sent: 0,
            written: Arc::new(AtomicU64::new(0)),
            alerts: VecDeque::new(),
        }
    }

    /// Share the written-item counter with `run_writer` so already-written
    /// alerts are pruned on enqueue instead of accumulating for the lifetime
    /// of a healthy connection.
    fn written_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.written)
    }

    fn prune_written(&mut self) {
        let written = self.written.load(Ordering::Acquire);
        while self
            .alerts
            .front()
            .is_some_and(|alert| alert.index < written)
        {
            self.alerts.pop_front();
        }
    }

    /// Close the channel so a draining writer observes its end.
    fn close(&mut self) {
        self.tx = None;
    }

    async fn send_message(&mut self, message: Message) -> Result<(), ()> {
        self.prune_written();
        let tx = self.tx.as_ref().ok_or(())?;
        tx.send(message).await.map_err(|_| ())?;
        self.sent += 1;
        Ok(())
    }

    async fn send_alert_frame(
        &mut self,
        frame: Frame,
        signal: whalerein_proto::SessionAlertSignal,
        already_carried: bool,
    ) -> Result<(), WsError> {
        self.send_frame_with_alert(frame, Some((signal, already_carried)))
            .await
    }

    async fn send_frame(&mut self, frame: Frame) -> Result<(), WsError> {
        self.send_frame_with_alert(frame, None).await
    }

    async fn send_frame_with_alert(
        &mut self,
        frame: Frame,
        alert: Option<(whalerein_proto::SessionAlertSignal, bool)>,
    ) -> Result<(), WsError> {
        self.prune_written();
        let raw = frame.encode()?;
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| WsError::Client("the transport writer is closed".into()))?;
        let index = self.sent;
        tx.send(Message::Binary(raw.into()))
            .await
            .map_err(|_| WsError::Client("the transport writer is closed".into()))?;
        self.sent += 1;
        if let Some((signal, already_carried)) = alert {
            self.alerts.push_back(HandedAlert {
                index,
                signal,
                already_carried,
            });
        }
        Ok(())
    }

    #[cfg(test)]
    fn pending_alerts_len(&self) -> usize {
        self.alerts.len()
    }

    /// Drop alerts the writer already wrote and return the unattempted suffix
    /// in FIFO order.
    fn recover(&mut self, exit: WriterExit) -> Vec<HandedAlert> {
        let first = exit.first_recoverable();
        while self.alerts.front().is_some_and(|alert| alert.index < first) {
            self.alerts.pop_front();
        }
        self.alerts.drain(..).collect()
    }
}

/// Presence bodies are one content-free byte: 0 offline, 1 online. Anything
/// else is outside the contract and is ignored, never parsed.
fn presence_transition(body: &[u8]) -> Option<bool> {
    match body {
        [0] => Some(false),
        [1] => Some(true),
        _ => None,
    }
}

/// Remember one outbound reliable publish until its ACK. Refuses when the
/// pending byte budget would be exceeded. TCP already guarantees ordered
/// delivery on a live WebSocket, so only the byte count and ACK deadline check
/// counter are retained (never a duplicate copy of the payload).
fn remember_pending(
    pending: &mut HashMap<u64, PendingAck>,
    pending_bytes: &mut usize,
    message_id: u64,
    bytes: usize,
) -> bool {
    if pending_bytes.saturating_add(bytes) > pending_budget() {
        return false;
    }
    *pending_bytes = pending_bytes.saturating_add(bytes);
    pending.insert(message_id, PendingAck { bytes, checks: 0 });
    true
}

fn receive_packet_bytes() -> u32 {
    whalerein_proto::default_transport_profile_values().packet_bytes
}

fn outgoing_epoch() -> u32 {
    super::router::relay_version()
}

/// Default number of attachment (and other request) handlers that may run off
/// the transport loop at once.
const DEFAULT_REQUEST_CONCURRENCY: usize = 8;

fn parse_request_concurrency(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_REQUEST_CONCURRENCY)
}

fn request_concurrency() -> usize {
    parse_request_concurrency(
        std::env::var("WHALEREIN_HUB_ATTACHMENT_CONCURRENCY")
            .ok()
            .as_deref(),
    )
}

/// Await one task while holding a concurrency permit.
///
/// The transport loop must keep answering keepalives while a slow upload runs,
/// so every inbound request is dispatched to its own task. The semaphore bounds
/// how many run at once; excess requests wait instead of starving the socket.
async fn run_with_permit<T>(
    permits: Arc<Semaphore>,
    task: impl std::future::Future<Output = T>,
) -> Option<T> {
    let Ok(_permit) = permits.acquire_owned().await else {
        return None;
    };
    Some(task.await)
}

/// One transport envelope backed by `whalerein.v1.WsFrame`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub flags: u16,
    pub message_id: u64,
    pub deadline_unix_ms: i64,
    pub error_code: u32,
    pub channel: String,
    pub correlation: String,
    pub body: Vec<u8>,
}

impl Frame {
    /// Build an empty frame for one channel. Exposed so out-of-crate tests can
    /// speak the same wire contract.
    pub fn new(kind: u8, channel: impl Into<String>) -> Self {
        Self {
            kind,
            flags: 0,
            message_id: 0,
            deadline_unix_ms: 0,
            error_code: 0,
            channel: channel.into(),
            correlation: String::new(),
            body: Vec::new(),
        }
    }

    /// Encode one canonical protobuf `whalerein.v1.WsFrame`.
    pub fn encode(&self) -> Result<Vec<u8>, WsError> {
        if !known_type(self.kind) {
            return Err(WsError::Client("unknown frame type".into()));
        }
        if self.flags & !FLAG_RELIABLE != 0 {
            return Err(WsError::Protocol("unknown frame flags".into()));
        }
        if self.channel.len() > u16::MAX as usize
            || self.correlation.len() > u16::MAX as usize
            || self.body.len() > MAX_FRAME
        {
            return Err(WsError::Client("frame exceeds the transport bound".into()));
        }
        let wire = whalerein_proto::WsFrame {
            r#type: i32::from(self.kind),
            flags: u32::from(self.flags),
            message_id: self.message_id,
            deadline_unix_ms: self.deadline_unix_ms,
            error_code: self.error_code,
            channel: self.channel.clone(),
            correlation: self.correlation.as_bytes().to_vec(),
            body: self.body.clone(),
            reason: 0,
            retry_after_ms: 0,
        };
        let raw = wire.encode_to_vec();
        if raw.len() > MAX_FRAME {
            return Err(WsError::Client("frame exceeds the transport bound".into()));
        }
        Ok(raw)
    }

    /// Decode one canonical protobuf `whalerein.v1.WsFrame` and enforce bounds.
    pub fn decode(raw: &[u8]) -> Result<Self, WsError> {
        if raw.is_empty() || raw.len() > MAX_FRAME {
            return Err(WsError::Client("frame is truncated or too large".into()));
        }
        let wire = whalerein_proto::WsFrame::decode(raw)
            .map_err(|_| WsError::Client("malformed WebSocket frame".into()))?;
        let kind = u8::try_from(wire.r#type)
            .ok()
            .filter(|k| known_type(*k))
            .ok_or_else(|| WsError::Client("unknown frame type".into()))?;
        if wire.flags & !u32::from(FLAG_RELIABLE) != 0 {
            return Err(WsError::Protocol("unknown frame flags".into()));
        }
        let correlation = String::from_utf8(wire.correlation)
            .map_err(|_| WsError::Client("frame correlation is not utf-8".into()))?;
        Ok(Self {
            kind,
            flags: wire.flags as u16,
            message_id: wire.message_id,
            deadline_unix_ms: wire.deadline_unix_ms,
            error_code: wire.error_code,
            channel: wire.channel,
            correlation,
            body: wire.body,
        })
    }
}

fn known_type(kind: u8) -> bool {
    whalerein_proto::WsFrameType::try_from(i32::from(kind))
        .is_ok_and(|t| t != whalerein_proto::WsFrameType::Unspecified)
}

/// One WebSocket endpoint. Credentials stay in memory and never appear in
/// logs.
#[derive(Clone)]
pub struct WsConfig {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub username: String,
    pub password: String,
    pub tls: Option<Arc<ClientConfig>>,
}

impl WsConfig {
    /// Build the endpoint with the documented default path.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            path: DEFAULT_PATH.to_string(),
            username: String::new(),
            password: String::new(),
            tls: None,
        }
    }

    /// Return the full WebSocket endpoint URL that `connect` dials.
    pub fn endpoint_url(&self) -> String {
        let scheme = if self.tls.is_some() { "wss" } else { "ws" };
        let path = if self.path.is_empty() {
            DEFAULT_PATH
        } else {
            self.path.as_str()
        };
        format!("{scheme}://{}:{}{path}", self.host, self.port)
    }
}

impl std::fmt::Debug for WsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path", &self.path)
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

/// TLS using a deployment-provided CA bundle.
pub fn tls_with_ca(ca: Vec<u8>) -> Arc<ClientConfig> {
    tls_with_ca_alpn(ca, None)
}

/// Root store combining the platform trust anchors with an optional
/// deployment-provided CA bundle.
///
/// A self-hosted Access node is commonly reached with a certificate from a
/// private CA. Adding that bundle to the platform roots keeps public
/// certificates trusted while the deployment CA is honoured everywhere the
/// same client is reused (enrollment probe, pairing invitation, WebSocket
/// handshake and WebSocket self-check).
pub(crate) fn roots_with_custom_ca(ca: Option<&[u8]>) -> rustls::RootCertStore {
    let mut roots = native_tls_roots();
    if let Some(ca) = ca {
        roots.add_parsable_certificates(rustls_pemfile::certs(&mut &ca[..]).flatten());
    }
    roots
}

/// Count the parsable certificates in one PEM bundle.
///
/// Zero means the bundle is unusable as a TLS root store, so callers that accept
/// an owner-supplied CA reject it before persisting anything.
pub fn parsable_ca_certificates(ca: &[u8]) -> usize {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add_parsable_certificates(rustls_pemfile::certs(&mut &ca[..]).flatten())
        .0
}

/// TLS client configuration for one caller-supplied CA bundle over HTTP/1.1.
///
/// Unlike [`tls_with_ca_alpn`] this keeps the platform trust anchors, so the
/// same client accepts a public certificate or the deployment CA. `ca` is
/// `None` for a deployment that relies on public certificates only.
pub fn tls_client_config(ca: Option<&[u8]>, alpn: Vec<Vec<u8>>) -> Arc<ClientConfig> {
    Arc::new(hybrid_tls(roots_with_custom_ca(ca), alpn))
}

/// TLS with an explicit ALPN list. WebSocket runs over HTTP/1.1 here.
pub fn tls_with_ca_alpn(ca: Vec<u8>, alpn: Option<Vec<Vec<u8>>>) -> Arc<ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_pemfile::certs(&mut ca.as_slice()).flatten());
    Arc::new(hybrid_tls(roots, alpn.unwrap_or_default()))
}

/// TLS using the platform trust store.
pub fn tls_with_native_roots_alpn() -> Result<Arc<ClientConfig>, String> {
    let roots = native_tls_roots();
    if roots.is_empty() {
        return Err("No platform TLS root certificates are available for the relay".into());
    }
    Ok(Arc::new(hybrid_tls(roots, vec![b"http/1.1".to_vec()])))
}

pub(super) fn native_tls_roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    roots
}

pub(super) fn hybrid_tls(roots: rustls::RootCertStore, alpn: Vec<Vec<u8>>) -> ClientConfig {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("the AWS-LC provider supports TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn;
    config
}

/// TLS configuration for external S3-compatible object storage presigned URLs.
///
/// Providers may not negotiate `X25519MLKEM768`; object bodies are already
/// end-to-end encrypted before upload.
pub(super) fn provider_tls(roots: rustls::RootCertStore) -> ClientConfig {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .expect("the AWS-LC provider supports TLS 1.3 and TLS 1.2")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

#[derive(Debug, thiserror::Error)]
pub enum WsError {
    #[error("relay rejected the Host credential")]
    CredentialRejected,
    #[error("relay client failed: {0}")]
    Client(String),
    #[error("relay protocol error: {0}")]
    Protocol(String),
}

/// Channels one Host uses. Canonical WebSocket channel names used by one Host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Channels {
    pub request: String,
    pub result: String,
    pub self_status_request: String,
    pub self_status_reply: String,
    pub presence: String,
}

/// Reliable Host event lane for one Device.
pub fn device_event_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/event")
}

/// Reliable Device query lane the Host subscribes to.
pub fn device_query_channel(host_id: &str, device_id: &str) -> String {
    format!("host/{host_id}/device/{device_id}/query")
}

impl Channels {
    pub fn new(host_id: &str) -> Self {
        Self {
            request: format!("host/{host_id}/request"),
            result: format!("host/{host_id}/result"),
            self_status_request: format!("host/{host_id}/svc/self-status/request"),
            self_status_reply: format!("host/{host_id}/svc/self-status/reply"),
            presence: format!("presence/{host_id}"),
        }
    }
}

/// Channel helpers for one Host.
pub fn channels(host_id: &str) -> Channels {
    Channels::new(host_id)
}

#[derive(Clone)]
struct Outbound {
    channel: String,
    body: Vec<u8>,
    reliable: bool,
}

fn outbound_message(outbound: super::router::Outbound, host_id: &str) -> Outbound {
    match outbound {
        super::router::Outbound::Event {
            device_id,
            envelope,
        } => Outbound {
            channel: device_event_channel(host_id, &device_id),
            body: envelope.encode_to_vec(),
            reliable: true,
        },
        super::router::Outbound::SessionAlert { signal } => Outbound {
            channel: format!("host/{host_id}/svc/alerts"),
            body: signal.encode_to_vec(),
            reliable: true,
        },
        super::router::Outbound::Live {
            device_id,
            envelope,
            ..
        } => Outbound {
            channel: format!("host/{host_id}/device/{device_id}/live"),
            body: envelope.encode_to_vec(),
            reliable: false,
        },
    }
}

/// Validate one Host id before it is embedded in channel names and the Host
/// bearer credential. The Host half rejects an unroutable local configuration
/// instead of retrying a credential Access can never accept.
fn valid_routing_host_id(host_id: &str) -> Result<(), WsError> {
    crate::http_url::validate_routing_host_id(host_id)
        .map_err(|error| WsError::Protocol(format!("invalid Host id: {}", error.message())))
}

/// Run the WebSocket transport until `shutdown` changes.
pub async fn run(
    router: Arc<HostRouter>,
    config: WsConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), WsError> {
    valid_routing_host_id(router.host_id())?;
    let revocation_router = Arc::downgrade(&router);
    let mut revocations = tokio::task::JoinSet::new();
    revocations.spawn(async move {
        let mut retry = tokio::time::interval(Duration::from_secs(2));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            retry.tick().await;
            let Some(router) = revocation_router.upgrade() else {
                break;
            };
            router.flush_owner_revocations().await;
        }
    });
    let permits = Arc::new(Semaphore::new(request_concurrency()));
    let channels = Channels::new(router.host_id());
    let mut reconnecting = false;
    let mut reconnect_delay = RECONNECT_DELAY;
    // One outage produces one diagnostic, not one per retry attempt.
    let mut reported_connection_failure = false;
    // Alerts already accepted by a connection whose outbox was discarded before
    // they reached the wire. The alert lane has no watch baseline to recover
    // from, so they are re-published on the replacement connection.
    let mut undelivered_alerts = UndeliveredAlerts::with_metrics(router.alert_metrics());
    loop {
        if *shutdown.borrow() {
            discard_unsent_alerts_on_shutdown(&router, None, &mut undelivered_alerts);
            return Ok(());
        }
        // A channel is scoped to the connection that authenticated it. Clear
        // the previous connection's channels and watches before any new
        // connection can be mistaken for them.
        if reconnecting {
            router.reset_connection();
        }
        reconnecting = true;
        // A blackholed TCP/TLS/WebSocket handshake can hold `connect` for its
        // full bound. `run` is documented to run until `shutdown` changes, so
        // race the handshake against the signal and leave cleanly; dropping the
        // connect future closes its socket and leaves no task behind.
        let connected = tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    discard_unsent_alerts_on_shutdown(&router, None, &mut undelivered_alerts);
                    return Ok(());
                }
                continue;
            }
            connected = connect(&config) => connected,
        };
        let (socket, connected_at) = match connected {
            Some(Ok(socket)) => (socket, std::time::Instant::now()),
            Some(Err(error)) => return Err(error),
            None => {
                // `log_connection_failure` records the disconnect once; the
                // previous explicit `note_cloud_lost` here double-counted every
                // failed reconnect attempt toward the urgent-migration window.
                log_connection_failure(&router, &mut reported_connection_failure);
                let wait = reconnect_delay;
                reconnect_delay = next_reconnect_delay(reconnect_delay, false);
                if wait_for_shutdown(&mut shutdown, wait).await {
                    discard_unsent_alerts_on_shutdown(&router, None, &mut undelivered_alerts);
                    return Ok(());
                }
                continue;
            }
        };
        let (sink, mut source) = socket.split();
        let (outbound_tx, mut outbound_rx) = mpsc::channel(outbound_capacity());
        let outbound_overflow = Arc::new(super::router::OverflowSignal::new());
        // Previews get their own bounded lane; the writer drains it only when
        // no control frame is queued, so preview pressure never displaces
        // control delivery.
        let live_lane = router.set_outbox(outbound_tx, outbound_overflow.clone());
        let (result_tx, mut result_rx) = mpsc::channel::<(String, Vec<u8>)>(64);
        let (writer_tx, writer_rx) = mpsc::channel::<Message>(OUTBOUND_CAPACITY);
        let mut writer_queue = WriterQueue::new(writer_tx);
        let writer_failure = Arc::new(tokio::sync::Notify::new());
        let writer_signal = Arc::clone(&writer_failure);
        // Live previews are held until HostReady and any carried alerts are
        // queued, so the replacement connection's first frames keep the
        // documented order: HostReady, carried alerts, then new traffic.
        let (live_ready_tx, live_ready_rx) = tokio::sync::watch::channel(false);
        let writer = tokio::spawn(run_writer(
            sink,
            writer_rx,
            live_lane,
            router.host_id().to_string(),
            writer_signal,
            live_ready_rx,
            writer_queue.written_counter(),
        ));
        let connection_generation = super::router::next_receive_generation();
        let mut presence = tokio::time::interval(Duration::from_millis(1500));
        let mut graceful_shutdown = false;
        let mut next_message_id: u64 = 1;
        let mut pending: HashMap<u64, PendingAck> = HashMap::new();
        let mut pending_bytes: usize = 0;
        let mut ack_check = tokio::time::interval(publish_retry_interval());
        ack_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        presence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_activity = tokio::time::Instant::now();
        // Access auto-subscribes the Host's fixed channels (request, self-status,
        // presence) on WS handshake and directly routes bound device presence
        // transitions to this Host, so the Host never sends SUBSCRIBE frames.
        reported_connection_failure = false;
        router.note_transport_connected();
        router.note_cloud_ready();
        let (mut last_counts, mut last_directory, mut last_presence) = {
            let directory = router.host_directory();
            let ready_body = host_ready(&router, false, connection_generation);
            let counts = (ready_body.agent_count, ready_body.connected_clients);
            let now = Some(tokio::time::Instant::now());
            let body = result_body(&router, ready_body);
            let message_id = next_message_id;
            next_message_id = next_message_id.wrapping_add(1).max(1);
            if !remember_pending(&mut pending, &mut pending_bytes, message_id, body.len()) {
                recycle_transport(&router, RecycleReason::PendingBudgetExhausted);
                writer_queue.close();
                let exit = writer.await.unwrap_or_else(|_| WriterExit::at_most_once());
                // No alert was handed to this connection's writer yet; only
                // HostReady was pending, so nothing is recovered here.
                let _ = writer_queue.recover(exit);
                undelivered_alerts.absorb(&mut outbound_rx);
                if wait_before_reconnect(
                    &router,
                    &mut shutdown,
                    &mut undelivered_alerts,
                    connected_at,
                    &mut reconnect_delay,
                )
                .await
                {
                    return Ok(());
                }
                continue;
            }
            if writer_queue
                .send_frame(Frame {
                    kind: TYPE_PUBLISH,
                    message_id,
                    body,
                    ..Frame::new(TYPE_PUBLISH, channels.result.clone())
                })
                .await
                .is_err()
            {
                log_ready_publish_failure(&router);
            }
            (counts, directory, now)
        };
        // Re-publish alerts carried from a recycled connection before taking new
        // outbox traffic. They were observed while a previous connection was up
        // and accepted by its outbox; device events in that queue are dropped
        // because clients resynchronize from their watch baseline.
        let mut carry_failed = false;
        let mut carry_recycle = RecycleReason::PublishWriteFailed;
        while let Some(signal) = undelivered_alerts.pop_front() {
            let outbound = outbound_message(
                super::router::Outbound::SessionAlert {
                    signal: signal.clone(),
                },
                router.host_id(),
            );
            let message_id = next_message_id;
            next_message_id = next_message_id.wrapping_add(1).max(1);
            if !remember_pending(
                &mut pending,
                &mut pending_bytes,
                message_id,
                outbound.body.len(),
            ) {
                // Keep the alert for the next connection and report the
                // remaining ones as still undelivered.
                undelivered_alerts.push_front(signal);
                carry_failed = true;
                carry_recycle = RecycleReason::PendingBudgetExhausted;
                break;
            }
            let frame = Frame {
                kind: TYPE_PUBLISH,
                message_id,
                body: outbound.body,
                ..Frame::new(TYPE_PUBLISH, outbound.channel)
            };
            if writer_queue
                .send_alert_frame(frame, signal.clone(), true)
                .await
                .is_err()
            {
                undelivered_alerts.push_front(signal);
                carry_failed = true;
                break;
            }
            router.alert_metrics().record_replayed();
        }
        if carry_failed {
            recycle_transport(&router, carry_recycle);
            writer_queue.close();
            let exit = writer.await.unwrap_or_else(|_| WriterExit::at_most_once());
            // Alerts this connection's writer never attempted are older than
            // the remaining carry and the discarded outbox; put them back at
            // the front in order.
            let recovered: Vec<whalerein_proto::SessionAlertSignal> = writer_queue
                .recover(exit)
                .into_iter()
                .map(|alert| alert.signal)
                .collect();
            undelivered_alerts.prepend_already_carried(recovered);
            undelivered_alerts.absorb(&mut outbound_rx);
            if wait_before_reconnect(
                &router,
                &mut shutdown,
                &mut undelivered_alerts,
                connected_at,
                &mut reconnect_delay,
            )
            .await
            {
                return Ok(());
            }
            continue;
        }
        // HostReady and every carried alert are now queued ahead of any
        // preview; the writer may start draining the live lane once control
        // is idle.
        let _ = live_ready_tx.send(true);
        // Alerts popped from the outbox in the iteration that ends this loop.
        // They are newer than anything the writer never attempted, so they are
        // merged into the carry buffer after the writer's recovered suffix.
        let mut loop_carried: Vec<whalerein_proto::SessionAlertSignal> = Vec::new();
        loop {
            // The overflow flag is authoritative: it survives a wakeup that
            // raced with another ready branch, so the reconnect is handled (and
            // diagnosed) exactly once and a queued alert is carried.
            if outbound_overflow.take() {
                recycle_transport(&router, RecycleReason::OutboxOverflow);
                break;
            }
            tokio::select! {
                _ = outbound_overflow.notified() => {
                    // The loop head records the pending overflow once and recycles.
                    continue;
                }
                Some(outbound) = outbound_rx.recv() => {
                    if outbound_overflow.take() {
                        // The control queue already overflowed; do not write an
                        // alert that is still queued to a connection about to be
                        // recycled. Carry it instead.
                        if let super::router::Outbound::SessionAlert { signal } = outbound {
                            loop_carried.push(signal);
                        }
                        recycle_transport(&router, RecycleReason::OutboxOverflow);
                        break;
                    }
                    // Keep the signal so a failed reliable publish can carry it
                    // to the replacement connection instead of losing it with
                    // this queue.
                    let alert = match &outbound {
                        super::router::Outbound::SessionAlert { signal } => Some(signal.clone()),
                        _ => None,
                    };
                    let Outbound { channel, body, reliable } = outbound_message(outbound, router.host_id());
                    let message_id = if reliable { next_message_id } else { 0 };
                    if reliable {
                        next_message_id = next_message_id.wrapping_add(1).max(1);
                        if !remember_pending(&mut pending, &mut pending_bytes, message_id, body.len()) {
                            if let Some(signal) = alert {
                                loop_carried.push(signal);
                            }
                            recycle_transport(&router, RecycleReason::PendingBudgetExhausted);
                            break;
                        }
                    }
                    let frame = Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channel) };
                    let sent = match alert.clone() {
                        Some(signal) => writer_queue.send_alert_frame(frame, signal, false).await,
                        None => writer_queue.send_frame(frame).await,
                    };
                    if sent.is_err() {
                        if let Some(signal) = alert {
                            loop_carried.push(signal);
                        }
                        recycle_transport(&router, RecycleReason::PublishWriteFailed);
                        break;
                    }
                }
                Some((channel, body)) = result_rx.recv() => {
                    let message_id = next_message_id;
                    next_message_id = next_message_id.wrapping_add(1).max(1);
                    if !remember_pending(&mut pending, &mut pending_bytes, message_id, body.len()) {
                        recycle_transport(&router, RecycleReason::PendingBudgetExhausted);
                        break;
                    }
                    let frame = Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channel) };
                    if writer_queue.send_frame(frame).await.is_err() {
                        recycle_transport(&router, RecycleReason::PublishWriteFailed);
                        break;
                    }
                }
                _ = ack_check.tick(), if !pending.is_empty() => {
                    let mut timed_out = 0usize;
                    pending.retain(|_, entry| {
                        entry.checks += 1;
                        // `checks` counts completed ACK-wait intervals. Removing
                        // at `>` leaves the initial interval plus the documented
                        // retry count before recycling the connection.
                        if entry.checks > MAX_PUBLISH_ATTEMPTS {
                            pending_bytes = pending_bytes.saturating_sub(entry.bytes);
                            timed_out += 1;
                            false
                        } else {
                            true
                        }
                    });
                    if timed_out > 0 {
                        recycle_transport(&router, RecycleReason::PublishRetryExhausted);
                        break;
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        graceful_shutdown = true;
                        break;
                    }
                }
                _ = presence.tick() => {
                    router.prune_expired();
                    let now = tokio::time::Instant::now();
                    let counts = router.presence_counts();
                    let directory = router.host_directory();
                    if last_presence.is_none_or(|last| summary_due(now.duration_since(last), counts != last_counts || directory != last_directory)) {
                        let ready_body = host_ready(&router, false, connection_generation);
                        last_counts = (ready_body.agent_count, ready_body.connected_clients);
                        last_directory = directory;
                        last_presence = Some(now);
                        let body = result_body(&router, ready_body);
                        let message_id = next_message_id;
                        next_message_id = next_message_id.wrapping_add(1).max(1);
                        if !remember_pending(&mut pending, &mut pending_bytes, message_id, body.len()) {
                            recycle_transport(&router, RecycleReason::PendingBudgetExhausted);
                            break;
                        }
                        let frame = Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channels.result.clone()) };
                        if writer_queue.send_frame(frame).await.is_err() {
                            recycle_transport(&router, RecycleReason::PublishWriteFailed);
                            break;
                        }
                    }
                }
                _ = ping.tick() => {
                    if last_activity.elapsed() >= IDLE_TIMEOUT {
                        recycle_transport(&router, RecycleReason::KeepaliveTimeout);
                        break;
                    }
                    if writer_queue
                        .send_message(Message::Ping(Vec::new().into()))
                        .await
                        .is_err()
                    {
                        recycle_transport(&router, RecycleReason::PingWriteFailed);
                        break;
                    }
                }
                _ = writer_failure.notified() => {
                    // The writer stopped (socket error or write timeout). Queued
                    // sends would fail, so recycle the connection instead of
                    // leaving a half-dead transport.
                    recycle_transport(&router, RecycleReason::WriterFailed);
                    break;
                }
                message = source.next() => {
                    let Some(Ok(message)) = message else {
                        // An EOF or socket error is a lost connection even
                        // without a Close frame; record it before reconnecting.
                        log_connection_failure(&router, &mut reported_connection_failure);
                        break;
                    };
                    match message {
                        Message::Binary(bytes) => {
                            last_activity = tokio::time::Instant::now();
                            let Ok(frame) = Frame::decode(bytes.as_ref()) else {
                                logging::warn(
                                    LogFields::new("transport", "frame_malformed")
                                        .with_error_code("transport_frame_malformed"),
                                    "the relay sent a malformed or unknown frame; recycling the connection",
                                );
                                router.record_transport_error(
                                    "transport_frame_malformed",
                                    "the relay sent a malformed or unknown frame; recycling the connection",
                                );
                                // A malformed frame ends this serving connection
                                // just like a close or EOF: count the disconnect
                                // and let the idle monitor see the degraded link.
                                log_connection_failure(
                                    &router,
                                    &mut reported_connection_failure,
                                );
                                break;
                            };
                            match frame.kind {
                                TYPE_DELIVER => {
                                    if frame.message_id != 0 {
                                        let _ = writer_queue.send_frame(Frame {
                                            kind: TYPE_ACK, message_id: frame.message_id,
                                            correlation: frame.channel.clone(),
                                            ..Frame::new(TYPE_ACK, frame.channel.clone())
                                        }).await;
                                    }
                                    if let Some(device) = frame.channel.strip_prefix("presence/device/") {
                                        // Access publishes the 1-byte transition for every
                                        // Device connection. Offline releases exactly this
                                        // Device's channels; the ready loop republishes the
                                        // decremented connected_clients.
                                        if presence_transition(&frame.body) == Some(false) {
                                            router.release_device(device);
                                        }
                                        continue;
                                    }
                                    if frame.channel == channels.presence {
                                        // Presence is derived from connection state,
                                        // never from the body. The only accepted body
                                        // is the one-byte online/offline transition;
                                        // its value is informational and any other
                                        // body is ignored without being parsed.
                                        if presence_transition(&frame.body).is_none() {
                                            logging::warn(
                                                LogFields::new("transport", "presence_body_invalid")
                                                    .with_error_code("transport_presence_body_invalid"),
                                                "ignored a presence body outside the contract",
                                            );
                                        }
                                        continue;
                                    }
                                    if frame.channel != channels.request
                                        && frame.channel != channels.self_status_request
                                    {
                                        continue;
                                    }
                                    let Ok(request) = HostRequest::decode(frame.body.as_slice()) else { continue };
                                    if RequestKind::try_from(request.kind) == Ok(RequestKind::Revocation) {
                                        if let Some(result) = router.handle(request).await {
                                            let body = result.encode_to_vec();
                                            let message_id = next_message_id;
                                            next_message_id = next_message_id.wrapping_add(1).max(1);
                                            if !remember_pending(&mut pending, &mut pending_bytes, message_id, body.len()) {
                                                recycle_transport(&router, RecycleReason::PendingBudgetExhausted);
                                                break;
                                            }
                                            let _ = writer_queue.send_frame(Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channels.result.clone()) }).await;
                                        }
                                        continue;
                                    }
                                    let router = Arc::clone(&router);
                                    let results = result_tx.clone();
                                    let result_channel = if frame.channel == channels.self_status_request {
                                        channels.self_status_reply.clone()
                                    } else {
                                        channels.result.clone()
                                    };
                                    let permits = Arc::clone(&permits);
                                    // An admitted command must finish and journal its
                                    // result even when the connection carrying the
                                    // request is lost: recovery reads the Host
                                    // journal after a reconnect. The semaphore keeps
                                    // detached work bounded.
                                    tokio::spawn(async move {
                                        let Some(Some(result)) = run_with_permit(permits, router.handle(request)).await else { return };
                                        // The router enforces request expiry; the frame
                                        // deadline is advisory on this lane.
                                        // The loop owns message ids and retries, so a
                                        // handler only hands over the channel and body.
                                        let _ = results.send((result_channel, result.encode_to_vec())).await;
                                    });
                                }
                                TYPE_ACK => {
                                    note_publish_rejected(&router, frame.error_code);
                                    if let Some(entry) = pending.remove(&frame.message_id) {
                                        pending_bytes = pending_bytes.saturating_sub(entry.bytes);
                                    }
                                }
                                _ => {}
                            }
                        }
                        Message::Close(close) => {
                            if close
                                .as_ref()
                                .is_some_and(|close| u16::from(close.code) == CLOSE_REVOKED)
                            {
                                return Err(WsError::CredentialRejected);
                            }
                            // A normal or unspecified close is still a loss of
                            // the serving connection: degrade and record it so
                            // urgent idle route checks can react to flapping.
                            log_connection_failure(&router, &mut reported_connection_failure);
                            break;
                        }
                        Message::Ping(payload) => {
                            last_activity = tokio::time::Instant::now();
                            let _ = writer_queue.send_message(Message::Pong(payload)).await;
                        }
                        Message::Pong(_) => {
                            last_activity = tokio::time::Instant::now();
                        }
                        Message::Text(_) => {
                            // WIRE (WebSocket transport): "The contract is
                            // binary-only: a text message is refused with close
                            // code 1003 (Unsupported Data)." Access enforces the
                            // same rule for its clients; silently ignoring a
                            // non-binary frame here would keep a connection that
                            // no conforming relay can have opened, so refuse it
                            // and reconnect.
                            logging::warn(
                                LogFields::new("transport", "frame_non_binary")
                                    .with_error_code("transport_frame_non_binary"),
                                "the relay sent a non-binary frame; refusing the connection",
                            );
                            router.record_transport_error(
                                "transport_frame_non_binary",
                                "the relay sent a non-binary frame; refusing the connection",
                            );
                            log_connection_failure(&router, &mut reported_connection_failure);
                            let _ = writer_queue
                                .send_message(Message::Close(Some(CloseFrame {
                                    code: CloseCode::Unsupported,
                                    reason: "binary frames only".into(),
                                })))
                                .await;
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
        if graceful_shutdown {
            let closing = host_ready(&router, true, connection_generation);
            let _ = writer_queue
                .send_frame(Frame {
                    kind: TYPE_PUBLISH,
                    message_id: next_message_id,
                    body: result_body(&router, closing),
                    ..Frame::new(TYPE_PUBLISH, channels.result.clone())
                })
                .await;
        }
        writer_queue.close();
        let exit = writer.await.unwrap_or_else(|_| WriterExit::at_most_once());
        let recovered = writer_queue.recover(exit);
        if graceful_shutdown {
            discard_unsent_alerts_on_shutdown_with(
                &router,
                Some(&mut outbound_rx),
                &mut undelivered_alerts,
                recovered.len() + loop_carried.len(),
            );
            return Ok(());
        }
        // Alerts the writer never attempted (queued behind a failing write) were
        // handed over before the alert the loop popped when it broke and before
        // anything still in the discarded outbox, so they go back to the carry
        // buffer first. The outbox-queued alerts are accepted last.
        for alert in recovered {
            undelivered_alerts.push_with_origin(alert.signal, alert.already_carried);
        }
        for signal in loop_carried {
            undelivered_alerts.push(signal);
        }
        undelivered_alerts.absorb(&mut outbound_rx);
        // A long-lived connection resets backoff; a flapping or slow-consumer
        // peer keeps doubling the wait up to the cap.
        if wait_before_reconnect(
            &router,
            &mut shutdown,
            &mut undelivered_alerts,
            connected_at,
            &mut reconnect_delay,
        )
        .await
        {
            return Ok(());
        }
    }
}

/// Wait out the reconnect backoff while remaining responsive to graceful
/// shutdown. Returns `true` when shutdown was requested and unsent alerts have
/// been discarded.
async fn wait_before_reconnect(
    router: &HostRouter,
    shutdown: &mut watch::Receiver<bool>,
    undelivered_alerts: &mut UndeliveredAlerts,
    connected_at: std::time::Instant,
    reconnect_delay: &mut Duration,
) -> bool {
    let healthy = connected_at.elapsed() >= STABLE_CONNECTION;
    let wait = if healthy {
        RECONNECT_DELAY
    } else {
        *reconnect_delay
    };
    *reconnect_delay = next_reconnect_delay(*reconnect_delay, healthy);
    if wait_for_shutdown(shutdown, wait).await {
        discard_unsent_alerts_on_shutdown(router, None, undelivered_alerts);
        return true;
    }
    false
}

struct PendingAck {
    bytes: usize,
    checks: u32,
}

/// Write one message with a hard deadline. A peer that stops reading must not
/// wedge the writer, because that would also stall the read half of the
/// connection (ACKs, PING, DELIVER).
async fn write_bounded<S>(sink: &mut S, message: Message, timeout: Duration) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
{
    matches!(
        tokio::time::timeout(timeout, sink.send(message)).await,
        Ok(Ok(()))
    )
}

/// Encode one best-effort live preview for the wire.
///
/// Live frames carry no message id, no reliable flag and no ACK bookkeeping. A
/// frame that cannot be encoded is dropped like any other lost preview.
fn live_message(outbound: super::router::Outbound, host_id: &str) -> Option<Message> {
    let Outbound { channel, body, .. } = outbound_message(outbound, host_id);
    let frame = Frame {
        kind: TYPE_PUBLISH,
        message_id: 0,
        body,
        ..Frame::new(TYPE_PUBLISH, channel)
    };
    frame.encode().ok().map(|raw| Message::Binary(raw.into()))
}

/// Write queued frames in priority order: control first, then the bounded live
/// lane.
///
/// A live preview is written only when no control frame is queued, so control
/// delivery never queues behind queued previews. When the control channel closes
/// (the connection is being recycled or shut down), remaining previews are
/// deliberately dropped: live delivery is best effort and a preview must not
/// extend teardown or delay the reconnect. The writer signals `failure` when it
/// stops so the main loop can recycle a half-dead socket, and reports how many
/// control items it fully wrote so alerts still queued behind a failed write
/// can be carried to the replacement connection.
async fn run_writer<S>(
    mut sink: S,
    mut control: mpsc::Receiver<Message>,
    live: Arc<LiveLane>,
    host_id: String,
    failure: Arc<tokio::sync::Notify>,
    mut live_open: tokio::sync::watch::Receiver<bool>,
    written_progress: Arc<AtomicU64>,
) -> WriterExit
where
    S: futures_util::Sink<Message> + Unpin,
{
    let mut live_enabled = *live_open.borrow();
    let mut written = 0u64;
    let mut control_failed = false;
    loop {
        // Control frames always win. Draining them before touching the live
        // lane is what keeps a preview burst from delaying an event or alert,
        // and it preserves HostReady → carried alerts → new control → previews.
        match control.try_recv() {
            Ok(message) => {
                if !write_bounded(&mut sink, message, WRITE_TIMEOUT).await {
                    control_failed = true;
                    break;
                }
                written += 1;
                written_progress.store(written, Ordering::Release);
                continue;
            }
            Err(mpsc::error::TryRecvError::Disconnected) => break,
            Err(mpsc::error::TryRecvError::Empty) => {}
        }
        if live_enabled {
            if let Some(outbound) = live.pop() {
                if let Some(message) = live_message(outbound, &host_id) {
                    if !write_bounded(&mut sink, message, WRITE_TIMEOUT).await {
                        break;
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                message = control.recv() => match message {
                    Some(message) => {
                        if !write_bounded(&mut sink, message, WRITE_TIMEOUT).await {
                            control_failed = true;
                            break;
                        }
                        written += 1;
                        written_progress.store(written, Ordering::Release);
                    }
                    None => break,
                },
                _ = live.wait_for_item() => {}
            }
        } else {
            tokio::select! {
                biased;
                message = control.recv() => match message {
                    Some(message) => {
                        if !write_bounded(&mut sink, message, WRITE_TIMEOUT).await {
                            control_failed = true;
                            break;
                        }
                        written += 1;
                        written_progress.store(written, Ordering::Release);
                    }
                    None => break,
                },
                changed = live_open.changed() => {
                    if changed.is_ok() && *live_open.borrow() {
                        live_enabled = true;
                    } else {
                        break;
                    }
                }
            }
        }
    }
    let _ = tokio::time::timeout(WRITE_TIMEOUT, sink.flush()).await;
    failure.notify_one();
    WriterExit {
        written,
        control_failed,
    }
}

/// Why the transport loop is recycling the current connection.
///
/// Every recycle is a first-class transport failure, not a silent reconnect:
/// it logs a bounded record and enters the transport diagnostics ring (which
/// also bumps the error counters). The event/code/message table is closed and
/// identifier-free; no host, device, route, session, event or payload value is
/// ever interpolated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecycleReason {
    OutboxOverflow,
    PublishRetryExhausted,
    PendingBudgetExhausted,
    PingWriteFailed,
    WriterFailed,
    PublishWriteFailed,
    KeepaliveTimeout,
}

impl RecycleReason {
    fn event(self) -> &'static str {
        match self {
            Self::OutboxOverflow => "outbox_overflow",
            Self::PublishRetryExhausted => "publish_retry_exhausted",
            Self::PendingBudgetExhausted => "pending_budget_exhausted",
            Self::PingWriteFailed => "ping_write_failed",
            Self::WriterFailed => "writer_failed",
            Self::PublishWriteFailed => "publish_write_failed",
            Self::KeepaliveTimeout => "keepalive_timeout",
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::OutboxOverflow => "transport_outbox_overflow",
            Self::PublishRetryExhausted => "transport_publish_retry_exhausted",
            Self::PendingBudgetExhausted => "transport_pending_budget_exhausted",
            Self::PingWriteFailed => "transport_ping_write_failed",
            Self::WriterFailed => "transport_writer_failed",
            Self::PublishWriteFailed => "transport_publish_write_failed",
            Self::KeepaliveTimeout => "transport_keepalive_timeout",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::OutboxOverflow => {
                "the outbound control queue overflowed; recycling the connection"
            }
            Self::PublishRetryExhausted => {
                "a reliable publish was not acknowledged in time; recycling the connection"
            }
            Self::PendingBudgetExhausted => {
                "the unacknowledged publish byte budget was exhausted; recycling the connection"
            }
            Self::PingWriteFailed => {
                "the WebSocket keepalive ping could not be queued; recycling the connection"
            }
            Self::WriterFailed => "the WebSocket writer stopped; recycling the connection",
            Self::PublishWriteFailed => {
                "a Host publish could not be queued to the connection writer; recycling the connection"
            }
            Self::KeepaliveTimeout => {
                "WebSocket keepalive timed out; recycling the connection"
            }
        }
    }
}

/// Record one bounded transport recycle and degrade the link.
fn recycle_transport(router: &HostRouter, reason: RecycleReason) {
    logging::warn(
        LogFields::new("transport", reason.event()).with_error_code(reason.code()),
        reason.message(),
    );
    router.record_transport_error(reason.code(), reason.message());
    router.note_cloud_lost();
}

/// Count and log alerts discarded by a graceful shutdown.
///
/// The alert lane is volatile, so a graceful shutdown cannot replay carried
/// transitions, alerts still queued in the outbox, or transitions the monitor
/// retained for the next connection; they are counted as `dropped` and reported
/// once. Alerts the connection writer never attempted are included through
/// `unwritten_writer_alerts`; an alert whose own write failed is ambiguous and
/// stays at-most-once, so it is not counted. The monitor's retained buffer is
/// closed first, under its own lock, so a transition flushed or observed
/// concurrently is either counted in the outbox drain or counted as dropped by
/// the closed queue — never lost uncounted and never counted twice. Device
/// events and live previews are baseline/best-effort classes and are not
/// counted. Alerts already written to the socket stay at-most-once and are
/// deliberately not counted as dropped.
fn discard_unsent_alerts_on_shutdown(
    router: &HostRouter,
    outbox: Option<&mut mpsc::Receiver<super::router::Outbound>>,
    carry: &mut UndeliveredAlerts,
) -> usize {
    discard_unsent_alerts_on_shutdown_with(router, outbox, carry, 0)
}

/// [`discard_unsent_alerts_on_shutdown`] plus alerts the writer never attempted.
fn discard_unsent_alerts_on_shutdown_with(
    router: &HostRouter,
    outbox: Option<&mut mpsc::Receiver<super::router::Outbound>>,
    carry: &mut UndeliveredAlerts,
    unwritten_writer_alerts: usize,
) -> usize {
    let mut dropped = router.discard_retained_session_alerts();
    dropped += carry.take_all();
    dropped += unwritten_writer_alerts;
    if let Some(outbox) = outbox {
        while let Ok(outbound) = outbox.try_recv() {
            if matches!(outbound, super::router::Outbound::SessionAlert { .. }) {
                dropped += 1;
            }
        }
    }
    if dropped > 0 {
        let metrics = router.alert_metrics();
        for _ in 0..dropped {
            metrics.record_dropped();
        }
        logging::warn(
            LogFields::new("transport", "shutdown_alerts_dropped")
                .with_error_code("transport_shutdown_alerts_dropped"),
            "graceful shutdown discarded unsent session alerts",
        );
    }
    dropped
}

/// Reliable-publish retry cadence. Production uses two seconds; the
/// test-support feature can shorten it so retry exhaustion is testable without
/// sleeping for the full schedule.
fn publish_retry_interval() -> Duration {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("WHALEREIN_HUB_TEST_PUBLISH_RETRY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    Duration::from_secs(2)
}

fn summary_due(elapsed: Duration, changed: bool) -> bool {
    elapsed >= Duration::from_secs(30) || (changed && elapsed >= Duration::from_secs(1))
}

fn host_ready(router: &HostRouter, closing: bool, connection_generation: u64) -> HostReady {
    let (display_name, os_family) = router.host_directory();
    let mut ready = HostReady {
        host_id: router.host_id().to_string(),
        connected_at_unix_ms: crate::util::now_unix_ms(),
        receive: Some(whalerein_proto::ReceiveAdvertisement {
            profile: whalerein_proto::TransportProfile::Default as i32,
            budget: Some(whalerein_proto::TransportBudget {
                packet_bytes: receive_packet_bytes(),
                envelope_bytes: whalerein_proto::default_transport_profile_values().envelope_bytes,
                bulk_concurrency: whalerein_proto::default_transport_profile_values()
                    .bulk_concurrency,
                reserved_bytes: whalerein_proto::default_transport_profile_values().reserved_bytes,
                transfer_timeout_ms: whalerein_proto::default_transport_profile_values()
                    .transfer_timeout_ms,
            }),
            connection_generation,
            relay_version: outgoing_epoch(),
        }),
        relay_version: outgoing_epoch(),
        route_closing: closing,
        display_name,
        os_family,
        ..Default::default()
    };
    router.sign_readiness(&mut ready);
    ready
}

fn result_body(router: &HostRouter, ready: HostReady) -> Vec<u8> {
    HostResult {
        request_id: String::new(),
        host_id: router.host_id().to_string(),
        status: OnlineStatus::Succeeded as i32,
        result_body: ready.encode_to_vec(),
        protocol_version: super::router::APPLICATION_PROTOCOL,
        relay_version: outgoing_epoch(),
        completed_at_unix_ms: crate::util::now_unix_ms(),
        ..Default::default()
    }
    .encode_to_vec()
}

fn log_connection_failure(router: &HostRouter, reported: &mut bool) {
    logging::warn(
        LogFields::new("transport", "connection_failed")
            .with_error_code("transport_connection_failed"),
        "the relay WebSocket connection failed; retrying",
    );
    router.note_cloud_lost();
    if !*reported {
        router.record_transport_error(
            "transport_connection_failed",
            "the relay connection failed; retrying",
        );
        *reported = true;
    }
}

fn log_ready_publish_failure(router: &HostRouter) {
    logging::warn(
        LogFields::new("transport", "ready_publish_failed")
            .with_error_code("transport_ready_publish_failed"),
        "the HostReady announcement could not be published",
    );
    router.record_transport_error(
        "transport_ready_publish_failed",
        "the HostReady announcement could not be published",
    );
}

fn next_reconnect_delay(current: Duration, healthy: bool) -> Duration {
    if healthy {
        RECONNECT_DELAY
    } else {
        current.saturating_mul(2).min(MAX_RECONNECT_DELAY)
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        changed = shutdown.changed() => changed.is_ok() && *shutdown.borrow(),
        _ = tokio::time::sleep(delay) => false,
    }
}

/// Connect and authenticate one WebSocket. `Ok(None)` means a TLS or transport
/// failure that is retried; `Some(Err(CredentialRejected))` is terminal.
async fn connect(
    config: &WsConfig,
) -> Option<
    Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        WsError,
    >,
> {
    let url = config.endpoint_url();
    let mut request = match url.into_client_request() {
        Ok(request) => request,
        Err(_) => return Some(Err(WsError::Client("invalid relay URL".into()))),
    };
    let headers = request.headers_mut();
    let credential = format!("Bearer {}:{}", config.username, config.password);
    match HeaderValue::from_str(&credential) {
        Ok(value) => {
            headers.insert("authorization", value);
        }
        Err(_) => return Some(Err(WsError::CredentialRejected)),
    }
    if let Ok(value) = HeaderValue::from_str(SUBPROTOCOL) {
        headers.insert("sec-websocket-protocol", value);
    }
    let connector = config
        .tls
        .as_ref()
        .map(|tls| Connector::Rustls(Arc::clone(tls)));
    let ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME));
    match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async_tls_with_config(request, Some(ws_config), true, connector),
    )
    .await
    {
        Ok(Ok((socket, _response))) => Some(Ok(socket)),
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(response))) => {
            if response.status() == tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED
                || response.status() == tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN
            {
                Some(Err(WsError::CredentialRejected))
            } else {
                None
            }
        }
        Ok(Err(_)) | Err(_) => None,
    }
}

/// Record a non-zero ACK for a Host publish.
///
/// Access answers `1` for a publish it refuses on policy grounds (foreign
/// channel, malformed body). The frame is at most once and recovery uses the
/// journaled application identity, so the pending entry is still removed and
/// the connection is not recycled; the rejection is made visible in the Host
/// diagnostics instead of only the log. Returns whether it was a rejection.
pub(crate) fn note_publish_rejected(router: &HostRouter, error_code: u32) -> bool {
    if error_code == 0 {
        return false;
    }
    logging::warn(
        LogFields::new("transport", "publish_rejected")
            .with_error_code("transport_publish_rejected"),
        "Access rejected a Host publish frame",
    );
    router.record_transport_error(
        "transport_publish_rejected",
        "Access rejected a Host publish frame",
    );
    true
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn frame_round_trips_the_documented_layout() {
        let frame = Frame {
            kind: TYPE_PUBLISH,
            flags: 0,
            message_id: 7,
            deadline_unix_ms: 1_700_000_000_000,
            error_code: 0,
            channel: "host/h/result".into(),
            correlation: "corr".into(),
            body: vec![1, 2, 3],
        };
        let raw = frame.encode().expect("encode");
        let decoded = Frame::decode(&raw).expect("decode");
        assert_eq!(decoded, frame);
    }

    #[test]
    fn frame_rejects_reserved_bits() {
        // Protobuf wire: field 1 (type) = 3 (Publish), field 2 (flags) = 2.
        let bad_flags = [0x08u8, TYPE_PUBLISH, 0x10, 0x02];
        assert!(matches!(
            Frame::decode(&bad_flags),
            Err(WsError::Protocol(_))
        ));
        let ok = Frame {
            flags: FLAG_RELIABLE,
            ..Frame::new(TYPE_PUBLISH, "host/h/result")
        }
        .encode()
        .expect("encode");
        assert!(Frame::decode(&ok).is_ok());
    }

    struct StalledSink;

    impl futures_util::Sink<Message> for StalledSink {
        type Error = std::io::Error;
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Pending
        }
        fn start_send(self: std::pin::Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            unreachable!("stalled sink never accepts a message")
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_bounded_fails_on_a_stalled_peer() {
        let mut sink = StalledSink;
        let started = Instant::now();
        assert!(
            !write_bounded(
                &mut sink,
                Message::Binary(Vec::new().into()),
                Duration::from_millis(20)
            )
            .await
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "write must be bounded"
        );
    }

    #[test]
    fn frame_rejects_bad_input() {
        let frame = Frame::new(TYPE_PUBLISH, "host/h/result");
        let raw = frame.encode().expect("encode");
        let mut bad_version = raw.clone();
        bad_version[0] = 9;
        assert!(Frame::decode(&bad_version).is_err());
        let mut unknown = raw.clone();
        unknown[1] = 200;
        assert!(Frame::decode(&unknown).is_err());
        assert!(Frame::decode(&raw[..10]).is_err());
        let truncated = &raw[..raw.len() - 1];
        assert!(Frame::decode(truncated).is_err());
        assert!(Frame::decode(&vec![0u8; MAX_FRAME + 1]).is_err());
    }

    #[test]
    fn host_events_route_to_the_device_lane() {
        let outbound = outbound_message(
            crate::transport::router::Outbound::Event {
                device_id: "device-1".into(),
                envelope: whalerein_proto::EventEnvelope::default(),
            },
            "host-1",
        );
        assert_eq!(outbound.channel, "host/host-1/device/device-1/event");
        assert!(outbound.reliable);
    }

    #[test]
    fn session_alerts_route_to_the_access_service_lane() {
        let signal = whalerein_proto::SessionAlertSignal {
            host_id: "host-1".into(),
            route_key: "a".repeat(32),
            event_id: "b".repeat(32),
            phase: 2,
            pending_count: 1,
            timestamp_unix_ms: 1_798_000_000_000,
            relay_version: 6,
        };
        let outbound = outbound_message(
            crate::transport::router::Outbound::SessionAlert {
                signal: signal.clone(),
            },
            "host-1",
        );
        assert_eq!(outbound.channel, "host/host-1/svc/alerts");
        assert!(outbound.reliable, "alerts use the reliable control class");
        assert_eq!(
            whalerein_proto::SessionAlertSignal::decode(outbound.body.as_slice()).unwrap(),
            signal
        );
    }

    #[test]
    fn channels_match_canonical_layout() {
        let channels = Channels::new("host-1");
        assert_eq!(channels.request, "host/host-1/request");
        assert_eq!(channels.result, "host/host-1/result");
        assert_eq!(
            device_event_channel("host-1", "device-1"),
            "host/host-1/device/device-1/event"
        );
        assert_eq!(
            device_query_channel("host-1", "device-1"),
            "host/host-1/device/device-1/query"
        );
        assert_eq!(
            channels.self_status_request,
            "host/host-1/svc/self-status/request"
        );
        assert_eq!(channels.presence, "presence/host-1");
    }

    #[test]
    fn pending_publishes_are_bounded_by_bytes() {
        let mut pending = HashMap::new();
        let mut bytes = 0usize;
        let mut id = 1u64;
        while remember_pending(&mut pending, &mut bytes, id, 1024 * 1024) {
            id += 1;
            assert!(id < 64, "the pending byte budget never refused a publish");
        }
        assert!(bytes <= MAX_PENDING_BYTES);
        assert_eq!(pending.len(), 8);
    }

    fn probe_alert(phase: i32) -> whalerein_proto::SessionAlertSignal {
        whalerein_proto::SessionAlertSignal {
            host_id: "host-1".into(),
            phase,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_recycled_outbox_carries_only_session_alerts_in_order() {
        let (sender, mut receiver) = mpsc::channel(8);
        sender
            .try_send(super::super::router::Outbound::Event {
                device_id: "device-1".into(),
                envelope: Default::default(),
            })
            .unwrap();
        sender
            .try_send(super::super::router::Outbound::SessionAlert {
                signal: probe_alert(2),
            })
            .unwrap();
        sender
            .try_send(super::super::router::Outbound::Live {
                device_id: "device-1".into(),
                envelope: Default::default(),
                #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                preview: None,
            })
            .unwrap();
        sender
            .try_send(super::super::router::Outbound::SessionAlert {
                signal: probe_alert(1),
            })
            .unwrap();
        drop(sender);

        let mut carry = UndeliveredAlerts::default();
        carry.absorb(&mut receiver);
        // Device events and live previews recover from the watch baseline or
        // the next committed update; only alerts are carried to the replacement
        // connection, in their original order.
        assert_eq!(carry.len(), 2, "only session alerts are carried");
        assert_eq!(carry.pop_front().expect("first alert").phase, 2);
        assert_eq!(carry.pop_front().expect("second alert").phase, 1);
        assert!(carry.pop_front().is_none());
    }

    #[tokio::test]
    async fn carried_alerts_are_bounded_and_drop_the_oldest() {
        let mut carry = UndeliveredAlerts::default();
        for index in 0..(UNDELIVERED_ALERTS_LIMIT + 2) {
            carry.push(probe_alert(i32::try_from(index).unwrap_or(i32::MAX)));
        }
        assert_eq!(carry.len(), UNDELIVERED_ALERTS_LIMIT);
        // The two oldest transitions were evicted; the newest stays.
        assert_eq!(carry.pop_front().expect("first retained").phase, 2);
        let mut last = None;
        while let Some(signal) = carry.pop_front() {
            last = Some(signal.phase);
        }
        assert_eq!(
            last,
            Some(i32::try_from(UNDELIVERED_ALERTS_LIMIT + 1).unwrap_or(i32::MAX))
        );
    }

    #[tokio::test]
    async fn carried_alert_metrics_count_every_admission_and_eviction() {
        let metrics = Arc::new(AlertMetrics::default());
        let mut carry = UndeliveredAlerts::with_metrics(Arc::clone(&metrics));
        for index in 0..(UNDELIVERED_ALERTS_LIMIT + 2) {
            carry.push(probe_alert(i32::try_from(index).unwrap_or(i32::MAX)));
        }
        assert_eq!(carry.len(), UNDELIVERED_ALERTS_LIMIT);
        assert_eq!(
            metrics.carried_total(),
            (UNDELIVERED_ALERTS_LIMIT + 2) as u64,
            "every admitted transition is counted as carried"
        );
        assert_eq!(
            metrics.dropped_total(),
            2,
            "each eviction of the oldest transition is counted as dropped"
        );
    }

    struct RecordingSink {
        frames: Arc<std::sync::Mutex<Vec<Frame>>>,
    }

    impl futures_util::Sink<Message> for RecordingSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            let Message::Binary(bytes) = item else {
                panic!("the Host sends binary frames only");
            };
            let frame = Frame::decode(bytes.as_ref()).expect("client frame");
            self.frames.lock().unwrap().push(frame);
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn control_message(channel: &str) -> Message {
        let frame = Frame {
            kind: TYPE_PUBLISH,
            message_id: 7,
            channel: channel.into(),
            body: vec![1, 2, 3],
            ..Frame::new(TYPE_PUBLISH, channel)
        };
        Message::Binary(frame.encode().expect("control frame").into())
    }

    fn probe_preview(device: &str) -> crate::transport::router::Outbound {
        crate::transport::router::Outbound::Live {
            device_id: device.into(),
            envelope: Default::default(),
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            preview: None,
        }
    }

    async fn wait_for_frames(
        frames: &Arc<std::sync::Mutex<Vec<Frame>>>,
        expected: usize,
    ) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let channels: Vec<String> = frames
                .lock()
                .unwrap()
                .iter()
                .map(|frame| frame.channel.clone())
                .collect();
            if channels.len() >= expected {
                return channels;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "writer did not flush the expected frames: {channels:?}"
            );
            tokio::task::yield_now().await;
        }
    }

    /// WIRE: "Control messages are never queued behind a live preview." Both
    /// lanes are populated before the writer starts, so the writer's choice is
    /// deterministic: every queued control frame is written before any preview.
    #[tokio::test]
    async fn control_frames_are_written_before_queued_live_previews() {
        let (control_tx, control_rx) = mpsc::channel(8);
        let live = Arc::new(LiveLane::new(8));
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failure = Arc::new(tokio::sync::Notify::new());
        control_tx
            .send(control_message("host/host-1/result"))
            .await
            .expect("queue control one");
        control_tx
            .send(control_message("host/host-1/svc/alerts"))
            .await
            .expect("queue control two");
        live.push(probe_preview("device-1"));
        live.push(probe_preview("device-2"));
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let writer = tokio::spawn(run_writer(
            RecordingSink {
                frames: Arc::clone(&frames),
            },
            control_rx,
            Arc::clone(&live),
            "host-1".into(),
            Arc::clone(&failure),
            gate_rx,
            Arc::new(AtomicU64::new(0)),
        ));
        drop(gate_tx);

        let channels = wait_for_frames(&frames, 4).await;
        assert_eq!(
            channels,
            vec![
                "host/host-1/result",
                "host/host-1/svc/alerts",
                "host/host-1/device/device-1/live",
                "host/host-1/device/device-2/live",
            ],
            "all queued control frames precede every preview"
        );

        // With no control queued, the writer keeps delivering previews.
        live.push(probe_preview("device-3"));
        let channels = wait_for_frames(&frames, 5).await;
        assert_eq!(
            channels[4], "host/host-1/device/device-3/live",
            "live delivery continues when control is idle"
        );

        // Closing the control channel means the connection is being recycled:
        // pending previews are dropped instead of extending teardown, and the
        // writer reports its exit to the main loop.
        drop(control_tx);
        live.push(probe_preview("device-4"));
        tokio::time::timeout(Duration::from_secs(1), failure.notified())
            .await
            .expect("the writer must report its exit");
        let _ = writer.await;
        assert_eq!(
            frames.lock().unwrap().len(),
            5,
            "a preview queued after control closed must not be written"
        );
        assert_eq!(
            live.len(),
            1,
            "the pending preview is discarded with the recycled connection's lane"
        );
    }

    /// HostReady and carried alerts must lead any preview on a replacement
    /// connection: the writer waits for the readiness gate before touching the
    /// live lane, so an early preview cannot overtake the connection handshake.
    #[tokio::test]
    async fn live_previews_wait_for_host_ready_before_being_written() {
        let (control_tx, control_rx) = mpsc::channel(8);
        let live = Arc::new(LiveLane::new(8));
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failure = Arc::new(tokio::sync::Notify::new());
        let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
        live.push(probe_preview("device-1"));
        let writer = tokio::spawn(run_writer(
            RecordingSink {
                frames: Arc::clone(&frames),
            },
            control_rx,
            Arc::clone(&live),
            "host-1".into(),
            Arc::clone(&failure),
            gate_rx,
            Arc::new(AtomicU64::new(0)),
        ));
        // Even with a preview queued, nothing is written before HostReady is
        // queued and the gate opens.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            frames.lock().unwrap().is_empty(),
            "a preview must not overtake the connection handshake"
        );
        control_tx
            .send(control_message("host/host-1/result"))
            .await
            .expect("queue HostReady");
        gate_tx.send(true).expect("open the live lane");
        let channels = wait_for_frames(&frames, 2).await;
        assert_eq!(
            channels,
            vec!["host/host-1/result", "host/host-1/device/device-1/live",],
            "HostReady precedes the queued preview"
        );
        drop(control_tx);
        tokio::time::timeout(Duration::from_secs(1), failure.notified())
            .await
            .expect("the writer must report its exit");
        let _ = writer.await;
    }

    #[test]
    fn presence_accepts_only_the_one_byte_transition() {
        assert_eq!(presence_transition(&[1]), Some(true));
        assert_eq!(presence_transition(&[0]), Some(false));
        // A crafted JSON body (the retired stale-request notice) and any other
        // shape are outside the contract and are ignored, never parsed.
        assert_eq!(presence_transition(br#"{"event":"request_stale"}"#), None);
        assert_eq!(presence_transition(&[1, 0]), None);
        assert_eq!(presence_transition(&[]), None);
    }

    fn recycle_test_router() -> (
        HostRouter,
        Arc<crate::observe::Diagnostics>,
        Arc<crate::observe::metrics::HubMetrics>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path().join("hub"))).unwrap();
        let router = HostRouter::new(
            hub,
            "host-1",
            crate::transport::crypto::HostIdentity::generate(),
        );
        let diagnostics = Arc::new(crate::observe::Diagnostics::new());
        let metrics = Arc::new(crate::observe::metrics::HubMetrics::new());
        router.set_diagnostics(Arc::clone(&diagnostics));
        router.set_hub_metrics(Arc::clone(&metrics));
        (router, diagnostics, metrics)
    }

    /// Every recycle path records one bounded, identifier-free transport
    /// diagnostic and counts it once; no diagnostic code becomes a metric label.
    #[test]
    fn every_transport_recycle_records_one_bounded_diagnostic() {
        let (router, diagnostics, metrics) = recycle_test_router();
        let cases = [
            (
                RecycleReason::OutboxOverflow,
                "outbox_overflow",
                "transport_outbox_overflow",
                "the outbound control queue overflowed; recycling the connection",
            ),
            (
                RecycleReason::PublishRetryExhausted,
                "publish_retry_exhausted",
                "transport_publish_retry_exhausted",
                "a reliable publish was not acknowledged in time; recycling the connection",
            ),
            (
                RecycleReason::PendingBudgetExhausted,
                "pending_budget_exhausted",
                "transport_pending_budget_exhausted",
                "the unacknowledged publish byte budget was exhausted; recycling the connection",
            ),
            (
                RecycleReason::PingWriteFailed,
                "ping_write_failed",
                "transport_ping_write_failed",
                "the WebSocket keepalive ping could not be queued; recycling the connection",
            ),
            (
                RecycleReason::WriterFailed,
                "writer_failed",
                "transport_writer_failed",
                "the WebSocket writer stopped; recycling the connection",
            ),
            (
                RecycleReason::PublishWriteFailed,
                "publish_write_failed",
                "transport_publish_write_failed",
                "a Host publish could not be queued to the connection writer; recycling the connection",
            ),
            (
                RecycleReason::KeepaliveTimeout,
                "keepalive_timeout",
                "transport_keepalive_timeout",
                "WebSocket keepalive timed out; recycling the connection",
            ),
        ];
        for (index, (reason, event, code, message)) in cases.into_iter().enumerate() {
            diagnostics.clear();
            recycle_transport(&router, reason);
            let recent = diagnostics.recent();
            assert_eq!(
                recent.len(),
                1,
                "{event}: one recycle must record exactly one diagnostic"
            );
            let error = &recent[0];
            assert_eq!(error.code, code);
            assert_eq!(error.layer, crate::runtime::ErrorLayer::Transport);
            assert_eq!(error.message, message);
            for forbidden in [
                "host-1", "device", "route", "session", "event_id", "payload", "token",
            ] {
                assert!(
                    !error.message.contains(forbidden),
                    "recycle diagnostic {code} must not carry {forbidden}"
                );
            }
            assert_eq!(reason.event(), event);
            assert_eq!(reason.code(), code);
            assert_eq!(reason.message(), message);
            assert_eq!(metrics.errors_total(), (index + 1) as u64);
            assert_eq!(router.recent_errors().len(), 1);
        }
        let rendered = metrics.render_prometheus();
        assert!(rendered.contains("whalerein_hub_errors_total 7"));
        assert!(!rendered.contains("host-1"));
        assert!(
            !rendered.contains("transport_outbox_overflow"),
            "diagnostic codes must not become metric labels:\n{rendered}"
        );
    }

    /// Graceful shutdown discards transport-owned carried and queued alerts,
    /// counts each as dropped, logs once, and never counts baseline-recoverable
    /// device events or already handed-off alerts.
    #[test]
    fn graceful_shutdown_counts_transport_owned_unsent_alerts() {
        let (router, diagnostics, _metrics) = recycle_test_router();
        let alert_metrics = router.alert_metrics();
        let (sender, mut outbox) = mpsc::channel(8);
        sender
            .try_send(super::super::router::Outbound::Event {
                device_id: "device-1".into(),
                envelope: Default::default(),
            })
            .unwrap();
        sender
            .try_send(super::super::router::Outbound::SessionAlert {
                signal: probe_alert(2),
            })
            .unwrap();
        sender
            .try_send(super::super::router::Outbound::SessionAlert {
                signal: probe_alert(4),
            })
            .unwrap();
        drop(sender);
        let mut carry = UndeliveredAlerts::with_metrics(Arc::clone(&alert_metrics));
        carry.push(probe_alert(1));
        carry.push(probe_alert(3));

        let dropped = discard_unsent_alerts_on_shutdown(&router, Some(&mut outbox), &mut carry);

        assert_eq!(dropped, 4, "two carried and two queued alerts are dropped");
        assert_eq!(alert_metrics.carried_total(), 2);
        assert_eq!(alert_metrics.dropped_total(), 4);
        assert_eq!(alert_metrics.replayed_total(), 0);
        assert_eq!(carry.len(), 0);
        assert!(
            outbox.try_recv().is_err(),
            "the discarded outbox is drained on shutdown"
        );
        assert!(
            diagnostics.recent().is_empty(),
            "an expected shutdown disposition is a warning and counter, not an error diagnostic"
        );

        // A shutdown noticed while reconnecting has no outbox, but carried
        // alerts still owe a disposition and are counted the same way.
        carry.push(probe_alert(5));
        assert_eq!(
            discard_unsent_alerts_on_shutdown(&router, None, &mut carry),
            1
        );
        assert_eq!(alert_metrics.carried_total(), 3);
        assert_eq!(alert_metrics.dropped_total(), 5);
        let rendered = alert_metrics.render();
        assert!(rendered.contains("whalerein_hub_session_alerts_total{disposition=\"dropped\"} 5"));
        assert!(!rendered.contains("host-1"));
        assert!(!rendered.contains("route_key"));
    }

    /// Graceful shutdown also drains the monitor-owned retained buffer: those
    /// alerts have no replacement connection and must not vanish uncounted, and
    /// a repeated drain must not count them again.
    #[tokio::test]
    async fn graceful_shutdown_counts_monitor_retained_alerts() {
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path().join("hub"))).unwrap();
        let router = HostRouter::new(
            hub,
            "host-1",
            crate::transport::crypto::HostIdentity::generate(),
        );
        let diagnostics = Arc::new(crate::observe::Diagnostics::new());
        router.set_diagnostics(Arc::clone(&diagnostics));
        let alert_metrics = router.alert_metrics();
        router.enable_session_alerts_with(crate::transport::router::SessionAlertConfig {
            tick: Duration::from_secs(3600),
            running_throttle: Duration::from_secs(15),
            query_timeout: Duration::from_secs(1),
            ..Default::default()
        });
        assert!(
            router.fixture_retain_session_alerts(2),
            "enabling the monitor installs the shared retained buffer"
        );
        assert_eq!(router.retained_session_alert_count(), 2);

        let mut carry = UndeliveredAlerts::with_metrics(Arc::clone(&alert_metrics));
        let dropped = discard_unsent_alerts_on_shutdown(&router, None, &mut carry);

        assert_eq!(dropped, 2, "both monitor-retained alerts are discarded");
        assert_eq!(
            router.retained_session_alert_count(),
            0,
            "the retained buffer is drained"
        );
        assert_eq!(alert_metrics.retained_total(), 2);
        assert_eq!(alert_metrics.dropped_total(), 2);
        assert_eq!(alert_metrics.carried_total(), 0);
        assert_eq!(alert_metrics.replayed_total(), 0);
        assert!(
            diagnostics.recent().is_empty(),
            "an expected shutdown disposition is a warning and counter, not an error diagnostic"
        );
        let rendered = alert_metrics.render();
        assert!(
            rendered.contains("whalerein_hub_session_alerts_total{disposition=\"dropped\"} 2"),
            "the dropped counter is exposed on /metrics:\n{rendered}"
        );
        assert!(!rendered.contains("host-1"));

        // A repeated shutdown drain must not count the drained alerts again.
        assert_eq!(
            discard_unsent_alerts_on_shutdown(&router, None, &mut carry),
            0
        );
        assert_eq!(alert_metrics.dropped_total(), 2);
    }

    fn alert_frame(phase: i32, message_id: u64) -> Frame {
        let signal = whalerein_proto::SessionAlertSignal {
            host_id: "host-1".into(),
            phase,
            ..Default::default()
        };
        Frame {
            kind: TYPE_PUBLISH,
            message_id,
            body: signal.encode_to_vec(),
            ..Frame::new(TYPE_PUBLISH, "host/host-1/svc/alerts")
        }
    }

    /// A sink that writes `allow` frames and then fails like a broken socket.
    struct FailingSink {
        frames: Arc<std::sync::Mutex<Vec<Frame>>>,
        allow: usize,
    }

    impl futures_util::Sink<Message> for FailingSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(self: std::pin::Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            let this = self.get_mut();
            if this.frames.lock().unwrap().len() >= this.allow {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "socket write failed",
                ));
            }
            let Message::Binary(bytes) = item else {
                panic!("the Host sends binary frames only");
            };
            let frame = Frame::decode(bytes.as_ref()).expect("client frame");
            this.frames.lock().unwrap().push(frame);
            Ok(())
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// An alert queued behind a failing socket write never reached the socket.
    /// The writer reports how far it got; the transport can carry that suffix
    /// to the replacement connection while the failed write stays at-most-once.
    #[tokio::test]
    async fn a_failed_write_reports_alerts_still_queued_behind_it() {
        let (control_tx, control_rx) = mpsc::channel::<Message>(8);
        let mut writer_queue = WriterQueue::new(control_tx);
        writer_queue
            .send_frame(Frame {
                message_id: 1,
                ..Frame::new(TYPE_PUBLISH, "host/host-1/result")
            })
            .await
            .expect("queue HostReady");
        writer_queue
            .send_alert_frame(alert_frame(2, 2), probe_alert(2), false)
            .await
            .expect("queue the awaiting_approval alert");
        writer_queue
            .send_alert_frame(alert_frame(1, 3), probe_alert(1), false)
            .await
            .expect("queue the running withdrawal behind it");

        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failure = Arc::new(tokio::sync::Notify::new());
        let live = Arc::new(LiveLane::new(8));
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let writer = tokio::spawn(run_writer(
            FailingSink {
                frames: Arc::clone(&frames),
                allow: 1,
            },
            control_rx,
            live,
            "host-1".into(),
            failure,
            gate_rx,
            writer_queue.written_counter(),
        ));
        let exit = writer.await.expect("writer task");
        assert_eq!(
            exit,
            WriterExit {
                written: 1,
                control_failed: true,
            },
            "HostReady wrote; the first alert write failed"
        );

        let recovered: Vec<i32> = writer_queue
            .recover(exit)
            .into_iter()
            .map(|alert| alert.signal.phase)
            .collect();
        assert_eq!(
            recovered,
            vec![1],
            "only the withdrawal queued behind the failed write is recovered; \
             the attempted awaiting_approval alert stays at-most-once"
        );
        let channels: Vec<String> = frames
            .lock()
            .unwrap()
            .iter()
            .map(|frame| frame.channel.clone())
            .collect();
        assert_eq!(
            channels,
            vec!["host/host-1/result"],
            "the withdrawal was never attempted on the dead socket"
        );

        // A live-lane failure leaves every queued control item unattempted; a
        // writer that panicked or was cancelled recovers nothing (at-most-once).
        assert_eq!(
            WriterExit {
                written: 1,
                control_failed: false
            }
            .first_recoverable(),
            1
        );
        assert_eq!(
            WriterExit {
                written: 1,
                control_failed: true
            }
            .first_recoverable(),
            2
        );
        assert_eq!(WriterExit::at_most_once().first_recoverable(), u64::MAX);
    }

    /// A healthy long-lived connection must prune already-written alerts from
    /// `WriterQueue.alerts` on enqueue so memory stays bounded across thousands
    /// of alert sends instead of growing without limit.
    #[tokio::test]
    async fn writer_queue_prunes_written_alerts_on_healthy_connection() {
        let queue_capacity = 8;
        let (control_tx, control_rx) = mpsc::channel::<Message>(queue_capacity);
        let mut writer_queue = WriterQueue::new(control_tx);
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let failure = Arc::new(tokio::sync::Notify::new());
        let live = Arc::new(LiveLane::new(8));
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        let writer = tokio::spawn(run_writer(
            RecordingSink {
                frames: Arc::clone(&frames),
            },
            control_rx,
            live,
            "host-1".into(),
            failure,
            gate_rx,
            writer_queue.written_counter(),
        ));

        let total = (OUTBOUND_CAPACITY as u64) * 3;
        let mut max_retained = 0usize;
        for index in 1..=total {
            writer_queue
                .send_alert_frame(alert_frame(2, index), probe_alert(2), false)
                .await
                .expect("queue alert on healthy connection");
            max_retained = max_retained.max(writer_queue.pending_alerts_len());
            if index % 16 == 0 {
                tokio::task::yield_now().await;
            }
        }
        assert!(
            max_retained <= queue_capacity + 2,
            "WriterQueue.alerts grew to {max_retained}, exceeding channel-bounded retention"
        );

        writer_queue.close();
        let exit = writer.await.expect("writer task");
        assert_eq!(exit.written, total);
        assert!(!exit.control_failed);
        assert!(
            writer_queue.recover(exit).is_empty(),
            "all healthy alerts were written so none need recovery"
        );
        assert_eq!(frames.lock().unwrap().len(), total as usize);
    }

    /// Recovered alerts are older than the remaining carry contents and the
    /// discarded outbox, so they are prepended in order. A recovered alert that
    /// was already carried is not counted as carried twice, and the 512 bound
    /// still evicts the oldest transition.
    #[test]
    fn recovered_alerts_keep_order_and_the_carry_bound() {
        let metrics = Arc::new(AlertMetrics::default());
        let mut carry = UndeliveredAlerts::with_metrics(Arc::clone(&metrics));
        carry.push_with_origin(probe_alert(3), false);
        carry.push_with_origin(probe_alert(4), true);
        carry.prepend_already_carried(vec![probe_alert(1), probe_alert(2)]);
        assert_eq!(carry.len(), 4);
        let phases: Vec<i32> = std::iter::from_fn(|| carry.pop_front())
            .map(|signal| signal.phase)
            .collect();
        assert_eq!(
            phases,
            vec![1, 2, 3, 4],
            "recovered alerts lead the remaining carry in FIFO order"
        );
        assert_eq!(
            metrics.carried_total(),
            1,
            "only the newly carried alert is counted; prepended and already-carried alerts are not"
        );
        assert_eq!(metrics.dropped_total(), 0);

        let metrics = Arc::new(AlertMetrics::default());
        let mut carry = UndeliveredAlerts::with_metrics(Arc::clone(&metrics));
        let recovered = (0..(UNDELIVERED_ALERTS_LIMIT as i32 + 3))
            .map(probe_alert)
            .collect();
        carry.prepend_already_carried(recovered);
        assert_eq!(carry.len(), UNDELIVERED_ALERTS_LIMIT);
        assert_eq!(
            carry.pop_front().expect("oldest kept").phase,
            3,
            "the oldest three transitions are evicted at the bound"
        );
        assert_eq!(metrics.dropped_total(), 3);
        assert_eq!(metrics.carried_total(), 0);
    }

    /// A slow socket blocks the writer while producers keep emitting previews.
    /// Memory stays at the 64-preview bound, the already-in-flight preview
    /// completes, and a control frame queued during the stall is written before
    /// every remaining preview.
    #[tokio::test]
    async fn a_slow_writer_bounds_the_live_lane_and_keeps_control_first() {
        struct SinkGate {
            open: std::sync::atomic::AtomicBool,
            entered: tokio::sync::Notify,
            waker: std::sync::Mutex<Option<std::task::Waker>>,
            frames: std::sync::Mutex<Vec<Frame>>,
        }

        impl SinkGate {
            fn new() -> Self {
                Self {
                    open: std::sync::atomic::AtomicBool::new(false),
                    entered: tokio::sync::Notify::new(),
                    waker: std::sync::Mutex::new(None),
                    frames: std::sync::Mutex::new(Vec::new()),
                }
            }

            fn release(&self) {
                self.open.store(true, std::sync::atomic::Ordering::SeqCst);
                if let Some(waker) = self.waker.lock().unwrap().take() {
                    waker.wake();
                }
            }

            fn channels(&self) -> Vec<String> {
                self.frames
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|frame| frame.channel.clone())
                    .collect()
            }
        }

        struct GatedSink(Arc<SinkGate>);

        impl futures_util::Sink<Message> for GatedSink {
            type Error = std::io::Error;

            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                let gate = &self.0;
                if gate.open.load(std::sync::atomic::Ordering::SeqCst) {
                    return std::task::Poll::Ready(Ok(()));
                }
                *gate.waker.lock().unwrap() = Some(cx.waker().clone());
                gate.entered.notify_one();
                if gate.open.load(std::sync::atomic::Ordering::SeqCst) {
                    std::task::Poll::Ready(Ok(()))
                } else {
                    std::task::Poll::Pending
                }
            }

            fn start_send(
                self: std::pin::Pin<&mut Self>,
                item: Message,
            ) -> Result<(), Self::Error> {
                let Message::Binary(bytes) = item else {
                    panic!("the Host sends binary frames only");
                };
                let frame = Frame::decode(bytes.as_ref()).expect("client frame");
                self.0.frames.lock().unwrap().push(frame);
                Ok(())
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let capacity = crate::transport::router::LIVE_OUTBOUND_CAPACITY;
        let (control_tx, control_rx) = mpsc::channel(8);
        let live = Arc::new(LiveLane::new(capacity));
        let gate = Arc::new(SinkGate::new());
        let failure = Arc::new(tokio::sync::Notify::new());
        let (_gate_tx, gate_rx) = tokio::sync::watch::channel(true);
        live.push(probe_preview("device-0"));
        let writer = tokio::spawn(run_writer(
            GatedSink(Arc::clone(&gate)),
            control_rx,
            Arc::clone(&live),
            "host-1".into(),
            Arc::clone(&failure),
            gate_rx,
            Arc::new(AtomicU64::new(0)),
        ));

        tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
            .await
            .expect("the writer must block on the first preview while the socket is slow");
        let total = 10_000u64;
        for index in 1..=total {
            live.push(probe_preview(&format!("device-{index}")));
        }
        assert_eq!(
            live.len(),
            capacity,
            "a slow socket must not let the live lane grow past its bound"
        );
        assert_eq!(
            live.dropped(),
            total - capacity as u64,
            "excess previews are dropped oldest-first"
        );
        assert!(
            gate.channels().is_empty(),
            "no frame completes while the socket is stalled"
        );

        control_tx
            .send(control_message("host/host-1/svc/alerts"))
            .await
            .expect("queue a control frame during the slow write");
        gate.release();

        let expected = 1 + 1 + capacity;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while gate.channels().len() < expected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the writer did not drain the bounded lanes: {:?}",
                gate.channels()
            );
            tokio::task::yield_now().await;
        }
        let channels = gate.channels();
        assert_eq!(channels.len(), expected);
        assert_eq!(
            channels[0], "host/host-1/device/device-0/live",
            "the preview already in flight completes when the socket recovers"
        );
        assert_eq!(
            channels[1], "host/host-1/svc/alerts",
            "control queued during the stall is written before the remaining previews"
        );
        assert_eq!(
            channels[2],
            format!(
                "host/host-1/device/device-{}/live",
                total - capacity as u64 + 1
            ),
            "the newest window of previews is retained"
        );
        assert!(channels[2..]
            .iter()
            .all(|channel| channel.ends_with("/live")));

        drop(control_tx);
        tokio::time::timeout(Duration::from_secs(1), failure.notified())
            .await
            .expect("the writer must report its exit");
        let _ = writer.await;
        assert_eq!(live.len(), 0, "the bounded lane drains after recovery");
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn a_new_config_uses_the_documented_default_endpoint() {
        let config = WsConfig::new("relay.example", 443);
        assert_eq!(config.path, DEFAULT_PATH);
        assert_eq!(config.username, "");
        assert_eq!(config.password, "");
        assert!(config.tls.is_none());
        assert_eq!(
            config.endpoint_url(),
            format!("ws://relay.example:443{DEFAULT_PATH}")
        );
    }

    #[test]
    fn the_host_directory_uses_the_explicit_profile_value() {
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path())).unwrap();
        let router = HostRouter::new(
            hub,
            "host-1",
            crate::transport::crypto::HostIdentity::generate(),
        );
        router.set_host_directory("Studio", "macos");
        assert_eq!(
            router.host_directory(),
            ("Studio".to_string(), "macos".to_string())
        );
        // A later rename replaces the value reported in the next HostReady.
        router.set_host_directory("Lab Mac", "linux");
        assert_eq!(
            router.host_directory(),
            ("Lab Mac".to_string(), "linux".to_string())
        );
    }

    #[test]
    fn custom_ca_tls_configuration_keeps_the_http11_alpn() {
        // No CA bundle means platform roots only; the ALPN list is what makes
        // the WebSocket handshake run over HTTP/1.1 and must survive the
        // deployment-CA path.
        let config = tls_client_config(None, vec![b"http/1.1".to_vec()]);
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
        // An unparsable bundle is ignored by the root store instead of
        // panicking; the handshake then fails against the platform roots.
        let with_ca = tls_client_config(
            Some(b"-----BEGIN CERTIFICATE-----\nnot-base64\n-----END CERTIFICATE-----\n"),
            Vec::new(),
        );
        assert!(with_ca.alpn_protocols.is_empty());
    }

    #[test]
    fn endpoint_url_keeps_an_explicit_path_and_switches_scheme_with_tls() {
        let config = WsConfig {
            tls: Some(std::sync::Arc::new(hybrid_tls(
                rustls::RootCertStore::empty(),
                vec![b"http/1.1".to_vec()],
            ))),
            path: "/relay/v1".into(),
            ..WsConfig::new("relay.example", 9443)
        };
        assert_eq!(config.endpoint_url(), "wss://relay.example:9443/relay/v1");
        let debug = format!("{config:?}");
        assert!(debug.contains("relay.example"));
        assert!(!debug.contains("password"));
    }

    #[test]
    fn ca_and_native_root_builders_return_usable_tls_configs() {
        assert!(tls_with_ca(Vec::new()).alpn_protocols.is_empty());
        let with_alpn = tls_with_ca_alpn(b"not a certificate".to_vec(), Some(vec![b"h2".to_vec()]));
        assert_eq!(with_alpn.alpn_protocols, vec![b"h2".to_vec()]);
        // The platform store is either present with HTTP/1.1 ALPN or reported
        // as unavailable; both are supported outcomes, never a panic.
        match tls_with_native_roots_alpn() {
            Ok(config) => assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]),
            Err(message) => assert!(message.contains("root certificates")),
        }
    }

    #[test]
    fn channels_helper_matches_the_canonical_layout() {
        let channels = channels("host-1");
        assert_eq!(channels.request, "host/host-1/request");
        assert_eq!(channels.result, "host/host-1/result");
    }

    #[test]
    fn live_outbound_uses_the_unreliable_device_lane() {
        let outbound = outbound_message(
            crate::transport::router::Outbound::Live {
                device_id: "device-1".into(),
                envelope: whalerein_proto::EventEnvelope::default(),
            },
            "host-1",
        );
        assert_eq!(outbound.channel, "host/host-1/device/device-1/live");
        assert!(!outbound.reliable);
    }

    #[test]
    fn frame_encode_rejects_unaddressable_input() {
        assert!(matches!(
            Frame::new(0, "host/h/result").encode(),
            Err(WsError::Client(_))
        ));
        let mut frame = Frame::new(TYPE_PUBLISH, "host/h/result");
        frame.flags = FLAG_RELIABLE << 1;
        assert!(matches!(frame.encode(), Err(WsError::Protocol(_))));
        let mut frame = Frame::new(TYPE_PUBLISH, "host/h/result");
        frame.channel = "x".repeat(usize::from(u16::MAX) + 1);
        assert!(matches!(frame.encode(), Err(WsError::Client(_))));
        let mut frame = Frame::new(TYPE_PUBLISH, "host/h/result");
        frame.body = vec![0u8; MAX_FRAME];
        assert!(matches!(frame.encode(), Err(WsError::Client(_))));
        // A body just inside the plaintext cap still overflows the encoded
        // envelope budget once the protobuf framing is included.
        let mut frame = Frame::new(TYPE_PUBLISH, "host/h/result");
        frame.body = vec![0u8; MAX_FRAME - 4];
        assert!(matches!(frame.encode(), Err(WsError::Client(_))));
    }

    #[test]
    fn frame_decode_rejects_unknown_types_and_non_utf8_correlation() {
        let unknown = whalerein_proto::WsFrame {
            r#type: 0,
            channel: "host/h/result".into(),
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            Frame::decode(&unknown),
            Err(WsError::Client(message)) if message == "unknown frame type"
        ));
        let bad_correlation = whalerein_proto::WsFrame {
            r#type: i32::from(TYPE_PUBLISH),
            correlation: vec![0xff, 0xfe],
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            Frame::decode(&bad_correlation),
            Err(WsError::Client(message)) if message == "frame correlation is not utf-8"
        ));
        let bad_flags = whalerein_proto::WsFrame {
            r#type: i32::from(TYPE_PUBLISH),
            flags: 2,
            ..Default::default()
        }
        .encode_to_vec();
        assert!(matches!(
            Frame::decode(&bad_flags),
            Err(WsError::Protocol(_))
        ));
    }

    #[test]
    fn request_concurrency_defaults_and_rejects_zero_or_garbage() {
        assert_eq!(parse_request_concurrency(None), DEFAULT_REQUEST_CONCURRENCY);
        assert_eq!(
            parse_request_concurrency(Some("  ")),
            DEFAULT_REQUEST_CONCURRENCY
        );
        assert_eq!(
            parse_request_concurrency(Some("0")),
            DEFAULT_REQUEST_CONCURRENCY
        );
        assert_eq!(
            parse_request_concurrency(Some("nope")),
            DEFAULT_REQUEST_CONCURRENCY
        );
        assert_eq!(parse_request_concurrency(Some("3")), 3);
    }

    #[test]
    fn host_ids_are_routable_and_bearer_safe() {
        for valid in [
            "host-1",
            "studio.mac",
            "host_1",
            "team?mac",
            "team%20mac",
            "team&mac",
            "team;mac",
        ] {
            assert!(valid_routing_host_id(valid).is_ok(), "rejected {valid:?}");
        }
        for invalid in [
            "", "team:mac", "host+1", "host#1", "host*1", "host/1", "host id", ".", "..", r"a\b",
        ] {
            assert!(
                matches!(valid_routing_host_id(invalid), Err(WsError::Protocol(_))),
                "accepted {invalid:?}"
            );
        }
    }

    #[test]
    fn reconnect_backoff_doubles_to_the_cap_and_resets_for_a_stable_connection() {
        let mut delay = RECONNECT_DELAY;
        for expected_secs in [2, 4, 8, 16, 30, 30] {
            delay = next_reconnect_delay(delay, false);
            assert_eq!(delay, Duration::from_secs(expected_secs));
        }
        assert_eq!(
            next_reconnect_delay(delay, true),
            RECONNECT_DELAY,
            "a long-lived connection must reset backoff"
        );
        assert_eq!(
            next_reconnect_delay(Duration::from_millis(500), false),
            Duration::from_secs(1),
            "the first retry must not be shorter than the initial delay"
        );
    }
}
