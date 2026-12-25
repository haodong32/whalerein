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

use std::collections::HashMap;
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

use super::router::HostRouter;

/// The subprotocol every client must request.
pub const SUBPROTOCOL: &str = "whalerein.v1";
/// Default hard bound for one frame, matching Access.
const MAX_FRAME: usize = 1 << 20;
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
    if pending_bytes.saturating_add(bytes) > MAX_PENDING_BYTES {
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
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        // A channel is scoped to the connection that authenticated it. Clear
        // the previous connection's channels and watches before any new
        // connection can be mistaken for them.
        if reconnecting {
            router.reset_connection();
        }
        reconnecting = true;
        let (socket, connected_at) = match connect(&config).await {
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
                    return Ok(());
                }
                continue;
            }
        };
        let (mut sink, mut source) = socket.split();
        const OUTBOUND_CAPACITY: usize = 512;
        let (outbound_tx, mut outbound_rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let outbound_overflow = Arc::new(tokio::sync::Notify::new());
        router.set_outbox(outbound_tx, outbound_overflow.clone());
        let (result_tx, mut result_rx) = mpsc::channel::<(String, Vec<u8>)>(64);
        let (writer_tx, mut writer_rx) = mpsc::channel::<Message>(OUTBOUND_CAPACITY);
        let writer_failure = Arc::new(tokio::sync::Notify::new());
        let writer_signal = Arc::clone(&writer_failure);
        let writer = tokio::spawn(async move {
            while let Some(message) = writer_rx.recv().await {
                if !write_bounded(&mut sink, message, WRITE_TIMEOUT).await {
                    break;
                }
            }
            let _ = tokio::time::timeout(WRITE_TIMEOUT, sink.flush()).await;
            writer_signal.notify_one();
        });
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
                router.note_cloud_lost();
                drop(writer_tx);
                let _ = writer.await;
                continue;
            }
            if send_frame(
                &writer_tx,
                Frame {
                    kind: TYPE_PUBLISH,
                    message_id,
                    body,
                    ..Frame::new(TYPE_PUBLISH, channels.result.clone())
                },
            )
            .await
            .is_err()
            {
                log_ready_publish_failure(&router);
            }
            (counts, directory, now)
        };
        loop {
            tokio::select! {
                _ = outbound_overflow.notified() => {
                    router.note_cloud_lost();
                    break;
                }
                Some(outbound) = outbound_rx.recv() => {
                    let Outbound { channel, body, reliable } = outbound_message(outbound, router.host_id());
                    let message_id = if reliable { next_message_id } else { 0 };
                    if reliable {
                        next_message_id = next_message_id.wrapping_add(1).max(1);
                        if !remember_pending(&mut pending, &mut pending_bytes, message_id, body.len()) {
                            router.note_cloud_lost();
                            break;
                        }
                    }
                    let frame = Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channel) };
                    if send_frame(&writer_tx, frame).await.is_err() {
                        router.note_cloud_lost();
                        break;
                    }
                }
                Some((channel, body)) = result_rx.recv() => {
                    let message_id = next_message_id;
                    next_message_id = next_message_id.wrapping_add(1).max(1);
                    if !remember_pending(&mut pending, &mut pending_bytes, message_id, body.len()) {
                        router.note_cloud_lost();
                        break;
                    }
                    let frame = Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channel) };
                    if send_frame(&writer_tx, frame).await.is_err() {
                        router.note_cloud_lost();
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
                        logging::warn(
                            LogFields::new("transport", "publish_retry_exhausted")
                                .with_error_code("transport_publish_retry_exhausted"),
                            "a reliable publish was not acknowledged in time; recycling the connection",
                        );
                        router.record_transport_error(
                            "transport_publish_retry_exhausted",
                            "a reliable publish was not acknowledged in time; recycling the connection",
                        );
                        router.note_cloud_lost();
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
                            router.note_cloud_lost();
                            break;
                        }
                        let frame = Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channels.result.clone()) };
                        if send_frame(&writer_tx, frame).await.is_err() {
                            router.note_cloud_lost();
                            break;
                        }
                    }
                }
                _ = ping.tick() => {
                    if last_activity.elapsed() >= IDLE_TIMEOUT {
                        logging::warn(
                            LogFields::new("transport", "keepalive_timeout")
                                .with_error_code("transport_keepalive_timeout"),
                            "WebSocket keepalive timed out; recycling the connection",
                        );
                        router.note_cloud_lost();
                        break;
                    }
                    if writer_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        router.note_cloud_lost();
                        break;
                    }
                }
                _ = writer_failure.notified() => {
                    // The writer stopped (socket error or write timeout). Queued
                    // sends would fail, so recycle the connection instead of
                    // leaving a half-dead transport.
                    router.note_cloud_lost();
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
                                        let _ = send_frame(&writer_tx, Frame {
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
                                                router.note_cloud_lost();
                                                break;
                                            }
                                            let _ = send_frame(&writer_tx, Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channels.result.clone()) }).await;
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
                            let _ = writer_tx.send(Message::Pong(payload)).await;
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
                            let _ = writer_tx
                                .send(Message::Close(Some(CloseFrame {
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
            let _ = send_frame(
                &writer_tx,
                Frame {
                    kind: TYPE_PUBLISH,
                    message_id: next_message_id,
                    body: result_body(&router, closing),
                    ..Frame::new(TYPE_PUBLISH, channels.result.clone())
                },
            )
            .await;
        }
        drop(writer_tx);
        let _ = writer.await;
        if graceful_shutdown {
            return Ok(());
        }
        // A long-lived connection resets backoff; a flapping or slow-consumer
        // peer keeps doubling the wait up to the cap.
        let healthy = connected_at.elapsed() >= STABLE_CONNECTION;
        let wait = if healthy {
            RECONNECT_DELAY
        } else {
            reconnect_delay
        };
        reconnect_delay = next_reconnect_delay(reconnect_delay, healthy);
        if wait_for_shutdown(&mut shutdown, wait).await {
            return Ok(());
        }
    }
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

async fn send_frame(writer: &mpsc::Sender<Message>, frame: Frame) -> Result<(), WsError> {
    let raw = frame.encode()?;
    writer
        .send(Message::Binary(raw.into()))
        .await
        .map_err(|_| WsError::Client("the transport writer is closed".into()))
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
