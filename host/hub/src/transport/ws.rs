//! Outbound WebSocket client for the Host relay.
//!
//! The Host opens one ordered connection and no listener. Access delivers
//! `HostRequest` frames on `host/{host}/request`; this loop routes them and
//! publishes `HostResult` / `HostEvent` frames on the result and event
//! channels. Connection loss is retried with backoff; channel state is cleared
//! so a replacement connection can never revive an old observation.
//!
//! The wire format is shared with Access (`services/access/internal/ws`). This
//! module owns the Host half of that envelope and never inspects an encrypted
//! payload.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use rustls::ClientConfig;
use tokio::sync::{mpsc, watch, Semaphore};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;
use whalerein_proto::{HostReady, HostRequest, HostResult, OnlineStatus, RequestKind};

use crate::observe::logging::{self, LogFields};

use super::router::HostRouter;

/// The only accepted envelope version.
const FRAME_VERSION: u8 = 1;
/// The subprotocol every client must request.
pub const SUBPROTOCOL: &str = "whalerein.v1";
/// Default hard bound for one frame, matching Access.
const MAX_FRAME: usize = 1 << 20;
/// Default URL path of the transport endpoint.
const DEFAULT_PATH: &str = "/v1/ws";
/// A stalled socket must not wedge the writer; the connection reconnects.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Outbound reliable publishes are retried this many times before the
/// connection is recycled (Access re-publishes rows without a result).
const MAX_PUBLISH_ATTEMPTS: u32 = 5;
/// The only defined frame flag: a reliable delivery.
const FLAG_RELIABLE: u16 = 1;

// Frame types. The numeric values are part of the wire contract.
const TYPE_SUBSCRIBE: u8 = 1;
const TYPE_PUBLISH: u8 = 3;
const TYPE_DELIVER: u8 = 4;
const TYPE_ACK: u8 = 5;
const TYPE_PING: u8 = 6;
const TYPE_PONG: u8 = 7;
#[allow(dead_code)]
const TYPE_REAUTH: u8 = 8;
const TYPE_CLOSE: u8 = 9;

/// Application close codes shared with Access.
const CLOSE_PERMIT_EXPIRED: u16 = 4401;
#[allow(dead_code)]
const CLOSE_REAUTH_FAILED: u16 = 4402;
const CLOSE_REVOKED: u16 = 4403;
const CLOSE_SLOW_CONSUMER: u16 = 4408;

/// Fixed header size: version, type, flags, message id, seq, deadline, error
/// code and the three channel/correlation/body length prefixes.
const FRAME_OVERHEAD: usize = 1 + 1 + 2 + 8 + 8 + 8 + 4 + 2 + 2 + 4;

/// Reliable deliveries keep their message id deduplicated for this window. A
/// lost ACK redelivers the same frame; handling it twice would execute a
/// command twice.
const DELIVERY_WINDOW: Duration = Duration::from_secs(600);
/// Bound on remembered delivery ids. The oldest entry is evicted, never the
/// whole set, so a burst cannot reopen an already handled id.
const DELIVERY_CAPACITY: usize = 4096;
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

/// Bounded, time-windowed inbound delivery de-duplication.
#[derive(Default)]
struct Deliveries {
    seen: HashMap<u64, Instant>,
    order: VecDeque<u64>,
}

impl Deliveries {
    /// Record one inbound reliable delivery. A repeated id inside the window
    /// is reported as a duplicate and must not be handled again.
    fn first_delivery(&mut self, message_id: u64) -> bool {
        if message_id == 0 {
            return true;
        }
        let now = Instant::now();
        while let Some(oldest) = self.order.front().copied() {
            let expired = self
                .seen
                .get(&oldest)
                .is_none_or(|at| now.duration_since(*at) > DELIVERY_WINDOW);
            if expired {
                self.order.pop_front();
                self.seen.remove(&oldest);
                continue;
            }
            break;
        }
        while self.order.len() >= DELIVERY_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        if self.seen.contains_key(&message_id) {
            return false;
        }
        self.seen.insert(message_id, now);
        self.order.push_back(message_id);
        true
    }
}

/// Remember one outbound reliable publish until its ACK. Refuses when the
/// pending byte budget would be exceeded.
fn remember_pending(
    pending: &mut HashMap<u64, PendingPublish>,
    pending_bytes: &mut usize,
    publish: PendingPublish,
) -> bool {
    let bytes = publish.body.len();
    if pending_bytes.saturating_add(bytes) > MAX_PENDING_BYTES {
        return false;
    }
    *pending_bytes = pending_bytes.saturating_add(bytes);
    pending.insert(publish.message_id, publish);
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

/// One transport envelope. The body is opaque protobuf.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub flags: u16,
    pub message_id: u64,
    pub seq: u64,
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
            seq: 0,
            deadline_unix_ms: 0,
            error_code: 0,
            channel: channel.into(),
            correlation: String::new(),
            body: Vec::new(),
        }
    }

    /// Encode the fixed big-endian layout Access decodes.
    pub fn encode(&self) -> Result<Vec<u8>, WsError> {
        if !known_type(self.kind) {
            return Err(WsError::Client("unknown frame type".into()));
        }
        if self.channel.len() > u16::MAX as usize
            || self.correlation.len() > u16::MAX as usize
            || self.body.len() > MAX_FRAME
        {
            return Err(WsError::Client("frame exceeds the transport bound".into()));
        }
        let total = FRAME_OVERHEAD + self.channel.len() + self.correlation.len() + self.body.len();
        if total > MAX_FRAME {
            return Err(WsError::Client("frame exceeds the transport bound".into()));
        }
        let mut raw = Vec::with_capacity(total);
        raw.push(FRAME_VERSION);
        raw.push(self.kind);
        raw.extend_from_slice(&self.flags.to_be_bytes());
        raw.extend_from_slice(&self.message_id.to_be_bytes());
        raw.extend_from_slice(&self.seq.to_be_bytes());
        raw.extend_from_slice(&(self.deadline_unix_ms as u64).to_be_bytes());
        raw.extend_from_slice(&self.error_code.to_be_bytes());
        raw.extend_from_slice(&(self.channel.len() as u16).to_be_bytes());
        raw.extend_from_slice(self.channel.as_bytes());
        raw.extend_from_slice(&(self.correlation.len() as u16).to_be_bytes());
        raw.extend_from_slice(self.correlation.as_bytes());
        raw.extend_from_slice(&(self.body.len() as u32).to_be_bytes());
        raw.extend_from_slice(&self.body);
        Ok(raw)
    }

    /// Decode one frame and enforce the size bound.
    pub fn decode(raw: &[u8]) -> Result<Self, WsError> {
        if raw.len() > MAX_FRAME || raw.len() < FRAME_OVERHEAD {
            return Err(WsError::Client("frame is truncated or too large".into()));
        }
        if raw[0] != FRAME_VERSION {
            return Err(WsError::Client("unsupported frame version".into()));
        }
        if !known_type(raw[1]) {
            return Err(WsError::Client("unknown frame type".into()));
        }
        let flags = u16::from_be_bytes([raw[2], raw[3]]);
        if flags & !FLAG_RELIABLE != 0 {
            return Err(WsError::Protocol("unknown frame flags".into()));
        }
        let message_id = u64::from_be_bytes(raw[4..12].try_into().expect("fixed width"));
        let seq = u64::from_be_bytes(raw[12..20].try_into().expect("fixed width"));
        if seq != 0 {
            return Err(WsError::Protocol(
                "reserved sequence field must be zero".into(),
            ));
        }
        let deadline_unix_ms =
            u64::from_be_bytes(raw[20..28].try_into().expect("fixed width")) as i64;
        let error_code = u32::from_be_bytes(raw[28..32].try_into().expect("fixed width"));
        let mut offset = 32;
        let channel_len =
            u16::from_be_bytes(raw[offset..offset + 2].try_into().expect("fixed width")) as usize;
        offset += 2;
        if raw.len() < offset + channel_len {
            return Err(WsError::Client("frame channel is truncated".into()));
        }
        let channel = String::from_utf8(raw[offset..offset + channel_len].to_vec())
            .map_err(|_| WsError::Client("frame channel is not utf-8".into()))?;
        offset += channel_len;
        if raw.len() < offset + 2 {
            return Err(WsError::Client("frame correlation is truncated".into()));
        }
        let correlation_len =
            u16::from_be_bytes(raw[offset..offset + 2].try_into().expect("fixed width")) as usize;
        offset += 2;
        if raw.len() < offset + correlation_len {
            return Err(WsError::Client("frame correlation is truncated".into()));
        }
        let correlation = String::from_utf8(raw[offset..offset + correlation_len].to_vec())
            .map_err(|_| WsError::Client("frame correlation is not utf-8".into()))?;
        offset += correlation_len;
        if raw.len() < offset + 4 {
            return Err(WsError::Client("frame body is truncated".into()));
        }
        let body_len =
            u32::from_be_bytes(raw[offset..offset + 4].try_into().expect("fixed width")) as usize;
        offset += 4;
        if raw.len() != offset + body_len {
            return Err(WsError::Client("frame body length does not match".into()));
        }
        Ok(Self {
            kind: raw[1],
            flags,
            message_id,
            seq,
            deadline_unix_ms,
            error_code,
            channel,
            correlation,
            body: raw[offset..].to_vec(),
        })
    }
}

fn known_type(kind: u8) -> bool {
    (TYPE_SUBSCRIBE..=TYPE_CLOSE).contains(&kind)
}

/// One WebSocket endpoint. Credentials stay in memory and never appear in
/// logs.
#[derive(Clone)]
pub struct WsConfig {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    pub username: String,
    pub password: String,
    pub keep_alive: Duration,
    pub tls: Option<Arc<ClientConfig>>,
}

impl WsConfig {
    /// Build the endpoint with the documented default path.
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            client_id: String::new(),
            username: String::new(),
            password: String::new(),
            keep_alive: Duration::from_secs(30),
            tls: None,
        }
    }
}

impl std::fmt::Debug for WsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("client_id", &self.client_id)
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

/// TLS using a deployment-provided CA bundle.
pub fn tls_with_ca(ca: Vec<u8>) -> Arc<ClientConfig> {
    tls_with_ca_alpn(ca, None)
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

/// Channels one Host uses. Channel names replace WebSocket topics one for one.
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

/// Presence lane one Device publishes its online/offline transition on. The
/// Host follows these for its staged peers so a disconnect releases that
/// Device's channels without waiting for a lease.
pub fn device_presence_channel(device_id: &str) -> String {
    format!("presence/device/{device_id}")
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

/// Run the WebSocket transport until `shutdown` changes.
pub async fn run(
    router: Arc<HostRouter>,
    config: WsConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), WsError> {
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
        let socket = match connect(&config).await {
            Some(Ok(socket)) => socket,
            Some(Err(error)) => return Err(error),
            None => {
                router.note_cloud_lost();
                log_connection_failure(&router, &mut reported_connection_failure);
                if shutdown_requested(&mut shutdown).await {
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
        let mut ready = false;
        let mut presence = tokio::time::interval(Duration::from_millis(1500));
        let mut last_presence: Option<tokio::time::Instant> = None;
        let mut last_counts = (0, 0);
        let mut graceful_shutdown = false;
        let mut confirmed_subs: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut next_message_id: u64 = 1;
        let mut pending: HashMap<u64, PendingPublish> = HashMap::new();
        let mut pending_bytes: usize = 0;
        let mut deliveries = Deliveries::default();
        let mut retry = tokio::time::interval(publish_retry_interval());
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        presence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Subscribe before any request can arrive; the ready advertisement
        // follows the first successful subscription acknowledgement. The
        // per-device query lanes are explicit in the WebSocket world: every
        // staged transport peer gets one, and new pairings add theirs below.
        let mut attempted_subs: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // The Host consumes queries on the request lane: Access admits a Device
        // query, stamps the connection scope and forwards it there. Subscribing
        // the Host to the Device query lane as well would deliver the raw,
        // unstamped frame next to the forwarded one.
        let mut initial_subs = vec![
            channels.request.clone(),
            channels.self_status_request.clone(),
            channels.presence.clone(),
        ];
        initial_subs.extend(router.device_presence_channels());
        for channel in initial_subs {
            if !attempted_subs.insert(channel.clone()) {
                continue;
            }
            let _ = send_frame(
                &writer_tx,
                Frame {
                    kind: TYPE_SUBSCRIBE,
                    ..Frame::new(TYPE_SUBSCRIBE, channel)
                },
            )
            .await;
        }
        loop {
            tokio::select! {
                _ = outbound_overflow.notified() => {
                    router.note_cloud_lost();
                    break;
                }
                Some(outbound) = outbound_rx.recv(), if ready => {
                    let Outbound { channel, body, reliable } = outbound_message(outbound, router.host_id());
                    let message_id = if reliable { next_message_id } else { 0 };
                    if reliable {
                        next_message_id = next_message_id.wrapping_add(1).max(1);
                        if !remember_pending(&mut pending, &mut pending_bytes, PendingPublish {
                            channel: channel.clone(), body: body.clone(), message_id, attempts: 0,
                        }) {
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
                Some((channel, body)) = result_rx.recv(), if ready => {
                    let message_id = next_message_id;
                    next_message_id = next_message_id.wrapping_add(1).max(1);
                    if !remember_pending(&mut pending, &mut pending_bytes, PendingPublish { channel: channel.clone(), body: body.clone(), message_id, attempts: 0 }) {
                        router.note_cloud_lost();
                        break;
                    }
                    let frame = Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channel) };
                    if send_frame(&writer_tx, frame).await.is_err() {
                        router.note_cloud_lost();
                        break;
                    }
                }
                _ = retry.tick(), if ready && !pending.is_empty() => {
                    let mut exhausted = 0usize;
                    pending.retain(|_, publish| {
                        publish.attempts += 1;
                        if publish.attempts > MAX_PUBLISH_ATTEMPTS {
                            exhausted += 1;
                            false
                        } else {
                            true
                        }
                    });
                    if exhausted > 0 {
                        logging::warn(
                            LogFields::new("transport", "publish_retry_exhausted")
                                .with_error_code("transport_publish_retry_exhausted"),
                            "a reliable publish exhausted its retries; recycling the connection",
                        );
                        router.record_transport_error(
                            "transport_publish_retry_exhausted",
                            "a reliable publish exhausted its retries; recycling the connection",
                        );
                        router.note_cloud_lost();
                        break;
                    }
                    let retries: Vec<PendingPublish> = pending.values().cloned().collect();
                    for publish in retries {
                        let frame = Frame { kind: TYPE_PUBLISH, message_id: publish.message_id, body: publish.body, ..Frame::new(TYPE_PUBLISH, publish.channel) };
                        if send_frame(&writer_tx, frame).await.is_err() {
                            break;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        graceful_shutdown = true;
                        break;
                    }
                }
                _ = presence.tick(), if ready => {
                    for channel in router.device_presence_channels() {
                        if !attempted_subs.insert(channel.clone()) {
                            continue;
                        }
                        let _ = send_frame(
                            &writer_tx,
                            Frame {
                                kind: TYPE_SUBSCRIBE,
                                ..Frame::new(TYPE_SUBSCRIBE, channel)
                            },
                        )
                        .await;
                    }
                    router.prune_expired();
                    let now = tokio::time::Instant::now();
                    let counts = router.presence_counts();
                    if last_presence.is_none_or(|last| summary_due(now.duration_since(last), counts != last_counts)) {
                        let ready_body = host_ready(&router, false, connection_generation);
                        last_counts = (ready_body.agent_count, ready_body.connected_clients);
                        last_presence = Some(now);
                        let body = result_body(&router, ready_body);
                        let message_id = next_message_id;
                        next_message_id = next_message_id.wrapping_add(1).max(1);
                        if !remember_pending(&mut pending, &mut pending_bytes, PendingPublish { channel: channels.result.clone(), body: body.clone(), message_id, attempts: 0 }) {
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
                _ = writer_failure.notified() => {
                    // The writer stopped (socket error or write timeout). Queued
                    // sends would fail, so recycle the connection instead of
                    // leaving a half-dead transport.
                    router.note_cloud_lost();
                    break;
                }
                message = source.next() => {
                    let Some(Ok(message)) = message else { break };
                    match message {
                        Message::Binary(bytes) => {
                            let Ok(frame) = Frame::decode(bytes.as_ref()) else {
                                break;
                            };
                            match frame.kind {
                                TYPE_DELIVER => {
                                    // Reliable deliveries are acknowledged, then
                                    // de-duplicated by message id, and only then
                                    // handled. A retry after a lost ACK is therefore
                                    // acknowledged again without running the work twice.
                                    if frame.message_id != 0 {
                                        let _ = send_frame(&writer_tx, Frame {
                                            kind: TYPE_ACK, message_id: frame.message_id,
                                            correlation: frame.channel.clone(),
                                            ..Frame::new(TYPE_ACK, frame.channel.clone())
                                        }).await;
                                    }
                                    if frame.message_id != 0
                                        && !deliveries.first_delivery(frame.message_id)
                                    {
                                        continue;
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
                                            if !remember_pending(&mut pending, &mut pending_bytes, PendingPublish { channel: channels.result.clone(), body: body.clone(), message_id, attempts: 0 }) {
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
                                    if frame.error_code == 0 {
                                        confirmed_subs.insert(frame.correlation.clone());
                                    }
                                    if !ready
                                        && confirmed_subs.contains(&channels.request)
                                        && confirmed_subs.contains(&channels.self_status_request)
                                        && confirmed_subs.contains(&channels.presence)
                                    {
                                        ready = true;
                                        reported_connection_failure = false;
                                        router.note_broker_connected();
                                        router.note_cloud_ready();
                                        let ready_body = host_ready(&router, false, connection_generation);
                                        last_counts = (ready_body.agent_count, ready_body.connected_clients);
                                        last_presence = Some(tokio::time::Instant::now());
                                        let body = result_body(&router, ready_body);
                                        let message_id = next_message_id;
                                        next_message_id = next_message_id.wrapping_add(1).max(1);
                                        if !remember_pending(&mut pending, &mut pending_bytes, PendingPublish { channel: channels.result.clone(), body: body.clone(), message_id, attempts: 0 }) {
                            router.note_cloud_lost();
                            break;
                        }
                                        if send_frame(&writer_tx, Frame { kind: TYPE_PUBLISH, message_id, body, ..Frame::new(TYPE_PUBLISH, channels.result.clone()) }).await.is_err() {
                                            log_ready_publish_failure(&router);
                                        }
                                    }
                                    if frame.error_code == 0x97 {
                                        let total = router.record_quota_rejected_publish();
                                        logging::warn(
                                            LogFields::new("transport", "publish_quota_exceeded")
                                                .with_error_code("transport_publish_quota_exceeded"),
                                            &format!("the relay rejected a publish: quota exceeded total={total}"),
                                        );
                                    }
                                    if let Some(publish) = pending.remove(&frame.message_id) {
                                        pending_bytes = pending_bytes.saturating_sub(publish.body.len());
                                    }
                                }
                                TYPE_PING => {
                                    let _ = send_frame(&writer_tx, Frame { kind: TYPE_PONG, message_id: frame.message_id, ..Frame::new(TYPE_PONG, "") }).await;
                                }
                                TYPE_PONG => {}
                                TYPE_CLOSE => {
                                    if frame.error_code == u32::from(CLOSE_REVOKED) {
                                        return Err(WsError::CredentialRejected);
                                    }
                                    break;
                                }
                                _ => {}
                            }
                        }
                        Message::Close(close) => {
                            if let Some(close) = close {
                                match u16::from(close.code) {
                                    CLOSE_REVOKED => return Err(WsError::CredentialRejected),
                                    CLOSE_PERMIT_EXPIRED | CLOSE_REAUTH_FAILED => {
                                        log_connection_failure(&router, &mut reported_connection_failure);
                                        break;
                                    }
                                    CLOSE_SLOW_CONSUMER => {
                                        log_connection_failure(&router, &mut reported_connection_failure);
                                        break;
                                    }
                                    _ => break,
                                }
                            }
                            break;
                        }
                        Message::Ping(payload) => {
                            let _ = send_frame(&writer_tx, Frame { kind: TYPE_PONG, body: payload.to_vec(), ..Frame::new(TYPE_PONG, "") }).await;
                        }
                        _ => {}
                    }
                }
            }
        }
        if graceful_shutdown && ready {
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
        if shutdown_requested(&mut shutdown).await {
            return Ok(());
        }
    }
}

#[derive(Clone)]
struct PendingPublish {
    channel: String,
    body: Vec<u8>,
    message_id: u64,
    attempts: u32,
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
        display_name: std::env::var("WHALEREIN_HUB_DISPLAY_NAME").unwrap_or_default(),
        os_family: std::env::var("WHALEREIN_HUB_OS").unwrap_or_default(),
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

async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        changed = shutdown.changed() => changed.is_ok() && *shutdown.borrow(),
        _ = tokio::time::sleep(Duration::from_secs(1)) => false,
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
    let scheme = if config.tls.is_some() { "wss" } else { "ws" };
    let url = format!("{scheme}://{}:{}{}", config.host, config.port, DEFAULT_PATH);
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
    match tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async_tls_with_config(request, None, true, connector),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_round_trips_the_documented_layout() {
        let frame = Frame {
            kind: TYPE_PUBLISH,
            flags: 0,
            message_id: 7,
            seq: 0,
            deadline_unix_ms: 1_700_000_000_000,
            error_code: 0,
            channel: "host/h/result".into(),
            correlation: "corr".into(),
            body: vec![1, 2, 3],
        };
        let raw = frame.encode().expect("encode");
        assert_eq!(raw[0], FRAME_VERSION);
        assert_eq!(raw[1], TYPE_PUBLISH);
        let decoded = Frame::decode(&raw).expect("decode");
        assert_eq!(decoded, frame);
    }

    #[test]
    fn frame_rejects_reserved_bits() {
        let mut raw = Frame::new(TYPE_PUBLISH, "host/h/result")
            .encode()
            .expect("encode");
        raw[2] = 0;
        raw[3] = 2; // unknown flag bit
        assert!(matches!(Frame::decode(&raw), Err(WsError::Protocol(_))));
        let mut raw = Frame::new(TYPE_PUBLISH, "host/h/result")
            .encode()
            .expect("encode");
        raw[19] = 1; // non-zero reserved sequence
        assert!(matches!(Frame::decode(&raw), Err(WsError::Protocol(_))));
        let mut raw = Frame::new(TYPE_PUBLISH, "host/h/result")
            .encode()
            .expect("encode");
        raw[3] = FLAG_RELIABLE as u8; // the defined reliable bit is accepted
        assert!(Frame::decode(&raw).is_ok());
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
    fn channels_replace_the_ws_topics() {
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
    fn deliveries_deduplicate_and_evict_oldest() {
        let mut deliveries = Deliveries::default();
        assert!(deliveries.first_delivery(1));
        assert!(!deliveries.first_delivery(1), "a redelivered id ran twice");
        assert!(deliveries.first_delivery(2));
        for id in 3..=(DELIVERY_CAPACITY as u64 + 8) {
            assert!(deliveries.first_delivery(id));
        }
        assert!(deliveries.seen.len() <= DELIVERY_CAPACITY);
        // The newest ids are still remembered after eviction.
        assert!(!deliveries.first_delivery(DELIVERY_CAPACITY as u64 + 8));
        assert!(deliveries.first_delivery(1), "the oldest id was evicted");
    }

    #[test]
    fn pending_publishes_are_bounded_by_bytes() {
        let mut pending = HashMap::new();
        let mut bytes = 0usize;
        let body = vec![0u8; 1024 * 1024];
        let mut id = 1u64;
        while remember_pending(
            &mut pending,
            &mut bytes,
            PendingPublish {
                channel: "host/h/result".into(),
                body: body.clone(),
                message_id: id,
                attempts: 0,
            },
        ) {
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
