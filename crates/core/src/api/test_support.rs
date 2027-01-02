//! Test-only fake Access HTTP server and fake DSH host used by Core tests.
//!
//! This is not compiled into the library. It exercises the real HTTP client,
//! Noise handshake, request polling and command paths without a network peer.

/// Protocol fixture types accepted by fake Access and Host drivers.
pub use whalerein_proto as wire;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::pairing::{default_capabilities, PROTOCOL_VERSION};
use crate::security::{
    channel_prologue, pairing_prologue, HandshakeSession, SecureChannel, StaticIdentity,
};
use crate::util::{sha256, sha256_hex};
use chacha20poly1305::aead::stream::EncryptorBE32;
use chacha20poly1305::aead::{Aead as _, Payload as AeadPayload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, Nonce};
use prost::Message;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use whalerein_proto::{
    ChannelHello, ChannelReady, CommandResult, ErrorCode, ErrorResponse, HostDirectory, HostInfo,
    HostList, HostRequest, OnlineStatus, PairingClaimRequest, PairingClaimResponse, PairingFinish,
    PairingHello, PairingHelloReply, PairingPhase, RequestKind, RequestReceipt, RequestState,
    ResponsePayload, SessionList, SessionSummary,
};

pub struct MockRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

pub struct MockResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub delay_ms: u64,
}

impl MockResponse {
    pub fn json<T: serde::Serialize>(status: u16, value: &T) -> Self {
        Self {
            status,
            body: serde_json::to_vec(value).unwrap(),
            delay_ms: 0,
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            body: Vec::new(),
            delay_ms: 0,
        }
    }
}

/// The one fixture PKCS#8 Ed25519 key used for App-session proofs in tests.
///
/// The signed canonical string and this key are the cross-component contract: a
/// golden signature test in `access::http::session_proof_tests` pins both, and
/// the fake Host verifies proofs with the matching public key.
///
/// Test-only: every consumer lives in a `#[cfg(test)]` module, but this module
/// is also compiled for dependents that enable the `test-support` feature, so an
/// ungated constant is dead code there and fails their `-D warnings` build.
#[cfg(test)]
pub(crate) const FIXTURE_SESSION_PROOF_KEY: &str =
    "MFECAQEwBQYDK2VwBCIEIEBVX8_htq2WRPytz3dGchBV_l5P71a1KpuAcmnIP6ZygSEAXWqO2VXVBSivN9KHeV_rF-5fFt_FgKfvsPPpM7FJKcs";

/// A minimal scripted WebSocket peer for transport recovery tests. It accepts
/// reconnect cycles, can ignore a fixed number of queries, can delay replies,
/// and can drop the connection on the next command-lane publish.
pub struct ScriptedWsServer {
    url: String,
    shared: Arc<ScriptedWsShared>,
}

struct ScriptedWsShared {
    connections: AtomicU64,
    ignore_queries: AtomicUsize,
    query_delay_ms: AtomicU64,
    close_on_command: AtomicBool,
    seen_queries: AtomicUsize,
    next_message_id: AtomicU64,
}

impl ScriptedWsServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}{}",
            listener.local_addr().unwrap(),
            whalerein_endpoint::WS_PATH
        );
        let shared = Arc::new(ScriptedWsShared {
            connections: AtomicU64::new(0),
            ignore_queries: AtomicUsize::new(0),
            query_delay_ms: AtomicU64::new(0),
            close_on_command: AtomicBool::new(false),
            seen_queries: AtomicUsize::new(0),
            next_message_id: AtomicU64::new(1),
        });
        let accept = shared.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let shared = accept.clone();
                tokio::spawn(async move {
                    serve_scripted_ws(shared, stream).await;
                });
            }
        });
        Self { url, shared }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Accepted WebSocket connections, cumulative.
    pub fn connections(&self) -> u64 {
        self.shared.connections.load(Ordering::SeqCst)
    }

    /// Query publications received, including ignored ones.
    pub fn seen_queries(&self) -> usize {
        self.shared.seen_queries.load(Ordering::SeqCst)
    }

    /// Ignore the next `count` query publications.
    pub fn ignore_queries(&self, count: usize) {
        self.shared.ignore_queries.store(count, Ordering::SeqCst);
    }

    /// Delay every query reply by `delay`.
    pub fn query_delay(&self, delay: Duration) {
        self.shared
            .query_delay_ms
            .store(delay.as_millis() as u64, Ordering::SeqCst);
    }

    /// Close the connection when it receives the next command-lane publish.
    pub fn close_on_command(&self) {
        self.shared.close_on_command.store(true, Ordering::SeqCst);
    }
}

async fn serve_scripted_ws(shared: Arc<ScriptedWsShared>, stream: tokio::net::TcpStream) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let socket = accept_ws_socket(stream).await;
    let (mut sink, mut incoming) = socket.split();
    let (outgoing, mut outgoing_rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
    let writer = tokio::spawn(async move {
        while let Some(message) = outgoing_rx.recv().await {
            if sink.send(message).await.is_err() {
                return;
            }
        }
    });
    shared.connections.fetch_add(1, Ordering::SeqCst);
    while let Some(message) = incoming.next().await {
        match message {
            Ok(WsMessage::Binary(bytes)) => {
                let Ok(frame) = crate::access::ws::Frame::decode(&bytes) else {
                    break;
                };
                match frame.kind {
                    Some(crate::access::ws::FrameType::Publish)
                        if frame.channel.ends_with("/query") =>
                    {
                        shared.seen_queries.fetch_add(1, Ordering::SeqCst);
                        let ignored = take_one(&shared.ignore_queries);
                        if ignored {
                            continue;
                        }
                        let Ok(request) = HostRequest::decode(frame.body.as_slice()) else {
                            continue;
                        };
                        let delay =
                            Duration::from_millis(shared.query_delay_ms.load(Ordering::SeqCst));
                        let reply_channel =
                            frame.channel.trim_end_matches("/query").to_owned() + "/reply";
                        let correlation = frame.correlation.clone();
                        let result = whalerein_proto::HostResult {
                            request_id: request.request_id.clone(),
                            host_id: request.host_id.clone(),
                            device_id: request.device_id.clone(),
                            status: OnlineStatus::Succeeded as i32,
                            command_id: request.command_id.clone(),
                            channel_id: request.channel_id.clone(),
                            relay_version: crate::access::transport::RELAY_EPOCH_V6,
                            ..Default::default()
                        };
                        let shared = shared.clone();
                        let outgoing = outgoing.clone();
                        tokio::spawn(async move {
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            let message_id =
                                shared.next_message_id.fetch_add(1, Ordering::SeqCst).max(1);
                            let reply = crate::access::ws::Frame {
                                kind: Some(crate::access::ws::FrameType::Deliver),
                                flags: crate::access::ws::FLAG_RELIABLE,
                                message_id,
                                channel: reply_channel,
                                correlation,
                                body: result.encode_to_vec(),
                                ..Default::default()
                            };
                            if let Ok(bytes) = reply.encode() {
                                let _ = outgoing.send(WsMessage::Binary(bytes.into()));
                            }
                        });
                    }
                    Some(crate::access::ws::FrameType::Publish)
                        if frame.channel.ends_with("/command")
                            && shared.close_on_command.swap(false, Ordering::SeqCst) =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            Ok(WsMessage::Ping(payload)) => {
                if outgoing.send(WsMessage::Pong(payload)).is_err() {
                    break;
                }
            }
            Ok(WsMessage::Close(_)) | Err(_) => break,
            Ok(_) => {}
        }
    }
    writer.abort();
}

fn take_one(counter: &AtomicUsize) -> bool {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        if current == 0 {
            return false;
        }
        match counter.compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(next) => current = next,
        }
    }
}

/// The unified Host's deterministic wire order for fake listings.
fn sort_wire_sessions(sessions: &mut [whalerein_proto::SessionSummary]) {
    sessions.sort_by(|left, right| {
        let left_active = left.needs_confirmation || left.running;
        let right_active = right.needs_confirmation || right.running;
        right_active
            .cmp(&left_active)
            .then_with(|| right.updated_at_unix_ms.cmp(&left.updated_at_unix_ms))
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
}

type Handler = Arc<dyn Fn(MockRequest) -> MockResponse + Send + Sync>;
type AsyncHandler =
    Arc<dyn Fn(MockRequest) -> Pin<Box<dyn Future<Output = MockResponse> + Send>> + Send + Sync>;
pub type HeaderHook = Arc<dyn Fn(&MockRequest) -> Vec<(String, String)> + Send + Sync>;

fn no_headers() -> HeaderHook {
    Arc::new(|_| Vec::new())
}

pub struct MockServer {
    url: url::Url,
    task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    pub async fn start(handler: Handler) -> Self {
        Self::start_with_headers(handler, no_headers()).await
    }

    /// Start an HTTP mock that can add response headers per request. Tests use
    /// this for Access protocol headers such as the Host-listing truncation
    /// flag, which the fixed response head cannot express.
    pub async fn start_with_headers(handler: Handler, headers: HeaderHook) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(serve_mock(stream, handler.clone(), headers.clone()));
            }
        });
        Self {
            url: url::Url::parse(&format!("http://{address}")).unwrap(),
            task,
        }
    }

    /// Start a mock whose handler can await test gates before it applies the
    /// request.
    ///
    /// A synchronous handler that blocks a runtime worker can strand the woken
    /// task on that worker's local queue; tests that must hold one request
    /// while another is served should use this entry point instead.
    pub async fn start_async(handler: AsyncHandler) -> Self {
        Self::start_async_with_headers(handler, no_headers()).await
    }

    pub async fn start_async_with_headers(handler: AsyncHandler, headers: HeaderHook) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(serve_mock_async(stream, handler.clone(), headers.clone()));
            }
        });
        Self {
            url: url::Url::parse(&format!("http://{address}")).unwrap(),
            task,
        }
    }

    /// Stop accepting connections so callers observe a transport failure.
    #[cfg(test)]
    pub fn stop(&self) {
        self.task.abort();
    }

    #[cfg(test)]
    pub async fn start_tls(handler: Handler) -> (Self, Vec<u8>) {
        Self::start_tls_with_headers(handler, no_headers()).await
    }

    #[cfg(test)]
    pub async fn start_tls_with_headers(handler: Handler, headers: HeaderHook) -> (Self, Vec<u8>) {
        use rustls::pki_types::PrivatePkcs8KeyDer;
        use std::net::IpAddr;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(IpAddr::from([127, 0, 0, 1])));
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let handler = handler.clone();
                let headers = headers.clone();
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        serve_mock(stream, handler, headers).await;
                    }
                });
            }
        });
        (
            Self {
                url: url::Url::parse(&format!("https://{address}")).unwrap(),
                task,
            },
            cert.pem().into_bytes(),
        )
    }

    pub fn url(&self) -> url::Url {
        self.url.clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_mock(
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    handler: Handler,
    headers: HeaderHook,
) {
    if let Some(request) = read_request(&mut stream).await {
        let extra_headers = headers(&request);
        let response = handler(request);
        write_mock_response(&mut stream, response, extra_headers).await;
    }
}

async fn serve_mock_async(
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    handler: AsyncHandler,
    headers: HeaderHook,
) {
    if let Some(request) = read_request(&mut stream).await {
        let extra_headers = headers(&request);
        let response = handler(request).await;
        write_mock_response(&mut stream, response, extra_headers).await;
    }
}

async fn write_mock_response(
    stream: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin),
    response: MockResponse,
    extra_headers: Vec<(String, String)>,
) {
    if response.delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(response.delay_ms)).await;
    }
    // Status zero simulates a persisted request whose HTTP receipt is lost.
    if response.status == 0 {
        return;
    }
    let reason = if response.status < 300 { "OK" } else { "Error" };
    // The relay-object read route is representation-selected by media
    // type. Tests script raw JSON fixtures and raw ciphertext through the
    // same mock, so expose JSON bodies as JSON and every other body as the
    // ciphertext stream.
    let content_type = if serde_json::from_slice::<serde_json::Value>(&response.body).is_ok() {
        "application/json"
    } else {
        "application/octet-stream"
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        reason,
        content_type,
        response.body.len()
    );
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(&response.body).await;
    let _ = stream.shutdown().await;
}

pub(crate) async fn read_request(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
) -> Option<MockRequest> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buffer.len() < body_start + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    Some(MockRequest {
        method,
        path,
        headers,
        body: buffer[body_start..(body_start + content_length).min(buffer.len())].to_vec(),
    })
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

/// Scripted lifecycle outcome returned by the fake Host for create and fork.
#[derive(Clone, Debug)]
pub enum LifecycleReply {
    Ready {
        session_id: String,
    },
    Warning {
        session_id: String,
        warning_code: String,
        warning_detail: Option<String>,
    },
    Failed {
        reason_code: String,
        retryable: bool,
    },
    Unknown {
        reason_code: String,
        reconcile_mode: String,
        reconcile_key: Option<String>,
    },
}

/// A pre-sealed attachment object used by golden-vector compatibility tests.
#[derive(Clone)]
pub struct FakeSealedAttachment {
    pub key: Vec<u8>,
    pub nonce: Vec<u8>,
    pub ciphertext: Vec<u8>,
    pub plaintext_sha256: Vec<u8>,
    pub plaintext_bytes: u64,
}

/// One Source attachment occurrence served by the fake Host.
#[derive(Clone)]
pub struct FakeAttachmentObject {
    pub session_id: String,
    pub attachment_ref: String,
    pub media_type: String,
    pub name: String,
    pub bytes: Vec<u8>,
    pub policy: whalerein_proto::AttachmentPolicy,
    /// Overrides `AttachmentMetadata.size` without changing the object's
    /// `plaintext_bytes`. `Some(0)` reproduces an old history row whose declared
    /// size is unknown.
    pub metadata_size: Option<u64>,
    /// Emits transfer-only metadata (no `object`) to exercise the retired path.
    pub transfer_only: bool,
    /// Pre-sealed object bytes used as-is instead of sealing `bytes`.
    pub sealed: Option<FakeSealedAttachment>,
}

impl FakeAttachmentObject {
    pub fn new(
        session_id: impl Into<String>,
        attachment_ref: impl Into<String>,
        name: impl Into<String>,
        bytes: Vec<u8>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            attachment_ref: attachment_ref.into(),
            media_type: "application/octet-stream".into(),
            name: name.into(),
            bytes,
            policy: whalerein_proto::AttachmentPolicy {
                max_total_bytes: 0,
                max_chunk_bytes: 64 * 1024,
                max_concurrent: 4,
                idle_timeout_ms: 30_000,
                overall_timeout_ms: 120_000,
            },
            metadata_size: None,
            transfer_only: false,
            sealed: None,
        }
    }

    /// Serve a pre-sealed object (for example a shared golden vector) instead
    /// of sealing `bytes` with the fake Host's generated key and nonce.
    pub fn with_sealed(mut self, sealed: FakeSealedAttachment) -> Self {
        self.sealed = Some(sealed);
        self
    }
}

/// Host-side STREAM frame size for the segmented attachment object.
const FAKE_ATTACHMENT_FRAME_BYTES: usize = 1024 * 1024;

/// Encrypt one attachment plaintext with the Host's fragmented STREAM profile.
fn encrypt_attachment_frames(
    key: &[u8; 32],
    nonce: &[u8; 7],
    aad: &[u8],
    plaintext: &[u8],
) -> Vec<u8> {
    let mut encryptor = EncryptorBE32::<ChaCha20Poly1305>::new(
        chacha20poly1305::aead::generic_array::GenericArray::from_slice(key),
        chacha20poly1305::aead::generic_array::GenericArray::from_slice(nonce),
    );
    let mut output = Vec::new();
    let mut rest = plaintext;
    while rest.len() > FAKE_ATTACHMENT_FRAME_BYTES {
        let (frame, tail) = rest.split_at(FAKE_ATTACHMENT_FRAME_BYTES);
        let sealed = encryptor
            .encrypt_next(AeadPayload { msg: frame, aad })
            .unwrap();
        output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        output.extend_from_slice(&sealed);
        rest = tail;
    }
    let sealed = encryptor
        .encrypt_last(AeadPayload { msg: rest, aad })
        .unwrap();
    output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
    output.extend_from_slice(&sealed);
    output
}

pub struct HistoryReadGate {
    pub entered: tokio::sync::oneshot::Sender<()>,
    pub release: tokio::sync::oneshot::Receiver<()>,
}

/// Canonical runtime snapshot fixture served by the fake Host.
/// The source agent every fake Host advertises by default.
pub const DEFAULT_FAKE_SOURCE_AGENT: &str = "test-agent";

/// Build one live approval whose public `wehalerein/v2/approval` digest matches
/// its own displayed facts. A routed client re-reads the approval and verifies
/// this digest before dispatching a decision, so every approval fixture that a
/// test resolves must be built (or resealed) this way.
pub fn live_approval(
    approval_id: &str,
    session_id: &str,
    state: whalerein_proto::ApprovalState,
    version: i64,
    expires_at_unix_ms: i64,
) -> whalerein_proto::Approval {
    let mut approval = whalerein_proto::Approval {
        approval_id: approval_id.into(),
        session_id: session_id.into(),
        tool_name: "fixture".into(),
        call_id: format!("call-{approval_id}"),
        reason: "review".into(),
        version,
        expires_at_unix_ms,
        state: state as i32,
        decision: whalerein_proto::ApprovalDecision::Unspecified as i32,
        instance_id: DEFAULT_FAKE_SOURCE_AGENT.into(),
        review_action: "Change one file".into(),
        review_target: "Sources/App.swift".into(),
        review_impact: "Replaces the selected file content.".into(),
        review_availability: whalerein_proto::ApprovalReviewAvailability::ApprovalReviewComplete
            as i32,
        ..Default::default()
    };
    seal_approval(&mut approval);
    approval
}

/// Recompute the public digest after a fixture mutates displayed facts. The
/// availability label mapping is the same one `ApprovalInfo::from` uses.
pub fn seal_approval(approval: &mut whalerein_proto::Approval) {
    if approval.instance_id.is_empty() {
        approval.instance_id = DEFAULT_FAKE_SOURCE_AGENT.into();
    }
    approval.digest = crate::security::approval_digest(
        &approval.approval_id,
        &approval.session_id,
        &approval.tool_name,
        &approval.call_id,
        &approval.reason,
        &approval.review_action,
        &approval.review_target,
        &approval.review_impact,
        crate::conversation::review_availability_token(approval.review_availability),
        approval.version,
        approval.expires_at_unix_ms,
    )
    .to_vec();
}

pub fn default_runtime_snapshot_json() -> String {
    serde_json::json!({
        "schema_version": 2,
        "generated_at_unix_ms": 1_700_000_010_000_i64,
        "started_at_unix_ms": 1_700_000_000_000_i64,
        "build": {
            "name": "whalerein-hub",
            "version": "0.1.0",
            "target": "aarch64-macos",
            "profile": "debug",
            "git_commit": "deadbeef"
        },
        "cloud": {
            "state": "ready",
            "authority": "cloud:workspace:region",
            "reconnects": 2,
            "last_ready_unix_ms": 1_700_000_009_000_i64,
            "last_error": null
        },
        "sources": [{
            "product": "codex",
            "name": "Work",
            "state": "attached",
            "channels": 1,
            "watches": 1,
            "last_attached_unix_ms": 1_700_000_005_000_i64,
            "last_error": null
        }],
        "channels": [{
            "id": "channel-1",
            "source": "host",
            "state": "open",
            "watches": 1,
            "opened_unix_ms": 1_700_000_006_000_i64,
            "last_activity_unix_ms": 1_700_000_009_500_i64
        }],
        "watches": [{
            "id": "watch-1",
            "channel": "channel-1",
            "source": "host",
            "state": "active",
            "replacements": 1,
            "started_unix_ms": 1_700_000_007_000_i64
        }],
        "recent_errors": [{
            "code": "adapter_attach_failed",
            "layer": "adapter",
            "trace_id": "0123456789abcdef0123456789abcdef",
            "message": "adapter attach failed",
            "at_unix_ms": 1_700_000_008_000_i64
        }]
    })
    .to_string()
}

pub struct FakeHost {
    pub identity: StaticIdentity,
    pub host_id: String,
    pub token: String,
    pub host_online: bool,
    pub hide_primary_from_hosts: bool,
    pub extra_host: bool,
    pub extra_host_online: bool,
    pub extra_host_session: String,
    pub revoked: bool,
    pub expire_request_id: Option<String>,
    pub revoke_after_hosts: bool,
    pub fail_revoke_before: bool,
    pub drop_revoke_receipt: bool,
    pub drop_pair_finish_once: bool,
    /// Host-owned grant identity returned on a successful FINISH. Empty means
    /// a legacy Host that predates Host-owned grants.
    pub pair_grant_id: String,
    pub pair_finish_calls: usize,
    pub standalone_pairing_status: Option<whalerein_proto::PairingClaimStatus>,
    pub standalone_pair_status_calls: usize,
    standalone_finish_request: Option<PairingClaimRequest>,
    standalone_finish_reply: Option<PairingClaimResponse>,
    pub pair_hello_calls: usize,
    pub pair_hello_delay_ms: u64,
    pub hello_terminal_response: Option<(ErrorCode, u16)>,
    pub unconfirmed_pair_finish_status: Option<u16>,
    pub committed_pair_finish_status: Option<u16>,
    pub fence_pair_finish_once: bool,
    pub fence_pair_finish_status: u16,
    pub saved_pair_finish: Option<(Vec<u8>, Vec<u8>)>,
    pub fail_hosts: bool,
    /// Answer the device directory with a 403 instead of a 401.
    pub forbid_hosts: bool,
    pub hosts_delay_ms: u64,
    /// Number of device-directory reads served (including rejected ones).
    pub hosts_queries: u64,
    /// Advisory pre-pair directory values served by the fake Access route.
    pub directory_display_name: String,
    pub directory_connected_clients: u32,
    pub directory_os_family: String,
    /// Force the directory route to fail with this status.
    pub directory_status: Option<u16>,
    /// Serve this raw malformed body instead of the protojson directory.
    pub directory_body: Option<Vec<u8>>,
    pub directory_delay_ms: u64,
    pub fail_pending_queue: bool,
    /// Test-only override for the session id a queue read reports.
    pub pending_queue_session_override: Option<String>,
    /// Test-only switch that answers a queue read with an unrelated payload.
    pub pending_queue_wrong_payload: bool,
    /// Test-only switch that answers every non-Ping query with an unrelated
    /// payload. Used to prove unexpected response variants are classified
    /// consistently across the query surface.
    pub wrong_payload: bool,
    pub query_error: Option<ErrorCode>,
    /// Raw `OnlineStatus` value served on query results, including values
    /// newer than this build's enum.
    pub query_status_raw: Option<i32>,
    /// Exact canonical runtime snapshot document served for diagnostics.
    /// `None` serves the fixture in [`default_runtime_snapshot_json`].
    pub runtime_snapshot: Option<String>,
    pub legacy_capabilities_error: Option<ErrorCode>,
    pub wait_timeouts: usize,
    pub wait_queries: usize,
    pub wait_last_timeout_ms: u32,
    pub wait_bad_id: bool,
    /// Pending input kinds served in `SessionWaitState` by wait queries.
    pub wait_pending_input: Vec<i32>,
    /// Overrides the `WaitReason` served by `WaitSession`.
    pub wait_reason: Option<i32>,
    /// Omit the `SessionWaitState` body from wait results, modelling an
    /// incomplete response shape.
    pub wait_omit_state: bool,
    pub message_reply_state: Option<whalerein_proto::MessageReplyState>,
    /// Raw `MessageReplyState` value served by `ReadMessageReply`, including
    /// values newer than this build's enum.
    pub message_reply_state_raw: Option<i32>,
    /// Optional explicit committed reference override.
    pub message_reply_committed: Option<whalerein_proto::CommittedMessageRef>,
    /// Pending input kinds served for `INPUT_REQUIRED`.
    pub message_reply_input: Vec<whalerein_proto::InputKind>,
    /// Raw pending-input values served for `INPUT_REQUIRED`, including values
    /// newer than this build's enum.
    pub message_reply_input_raw: Option<Vec<i32>>,
    pub wait_drop_channel_once: bool,
    pub wait_replaced_once: bool,
    pub wait_extra_replacements: usize,
    pub wait_source_unauthorized_once: bool,
    pub wait_corrupt_source_error_once: bool,
    pub wait_conflicting_source_error_once: bool,
    pub wait_forged_success_once: bool,
    pub wait_foreign_frame_once: bool,
    corrupt_source_error: bool,
    conflicting_source_error: bool,
    forged_source_success: bool,
    foreign_frame_error: bool,
    pub wait_replace_at: usize,
    pub wait_unavailable_at: usize,
    pub fail_handshake_polls_after_replacement: bool,
    pub fail_handshake_polls: bool,
    /// Non-empty result body served on the Msg 3 handshake completion.
    pub handshake_completion_body: Vec<u8>,
    /// Error returned for every read-only `CheckVersions` query. Used to prove
    /// that a version-check failure is classified instead of looping.
    pub version_check_error: Option<ErrorCode>,
    /// Answer `CheckVersions` with an unrelated payload.
    pub wrong_version_check_payload: bool,
    /// Error returned for `WatchSession` start, to exercise watch-start
    /// terminal versus retryable classification.
    pub watch_start_error: Option<ErrorCode>,
    /// Raw `RunPhase` value served in `WatchReady.state`, including values
    /// newer than this build's enum.
    pub watch_run_phase: Option<i32>,
    /// Exact version-check rows returned when the query succeeds.
    pub version_checks: Option<Vec<whalerein_proto::VersionCheck>>,
    handshake_request_ids: HashSet<String>,
    pending_source_error: Option<ErrorCode>,
    pub wait_ids: Vec<String>,
    pub wait_cancel_ids: Vec<String>,
    pub wait_timeout_values: Vec<u32>,
    pub wait_receipt_delay_ms: u64,
    pub channel_receipt_delay_ms: u64,
    pub close_ws_after_next_handshake: bool,
    pub channel_handshake_steps: usize,
    pending_wait_delay_ms: u64,
    pub drop_channel_after_command: bool,
    pub reject_channel_handshakes: bool,
    /// Reject handshake attempts as a terminal `Rejected` result carrying this
    /// wire code, so a caller can prove the code and its action/exit contract
    /// survive the rejection path.
    pub handshake_rejection: Option<ErrorCode>,
    /// Overrides the capabilities the fake Host advertises in `ChannelReady`.
    /// `None` advertises the production default set.
    pub channel_capabilities: Option<whalerein_proto::CapabilitySet>,
    /// Receive advertisement the device supplied in `ChannelHello`.
    pub last_hello_receive: Option<whalerein_proto::ReceiveAdvertisement>,
    /// Whether the device advertised `ChannelHello.catalog_changed_events`.
    pub last_hello_catalog_changed_events: bool,
    /// Grant identity the device sent in the last authenticated `ChannelHello`.
    pub last_hello_grant_id: String,
    /// Serialized `ScopedAuthority` the device carried in the last
    /// authenticated `ChannelHello.scoped_authority` (empty when standalone).
    pub last_hello_scoped_authority: Vec<u8>,
    /// Authority staged by the pending message-1 hello, per negotiation id.
    pending_authorities: HashMap<String, whalerein_proto::ScopedAuthority>,
    /// Session proof the device carried in the last accepted message 3.
    pub last_session_proof: Option<whalerein_proto::SessionProof>,
    /// `POST /v1/hosts/{id}/authority` relay requests Access served.
    pub authority_relay_calls: usize,
    /// `POST /v1/sessions/{id}/proof` requests Access served.
    pub session_proof_posts: usize,
    /// Raw authority bytes relayed by the last renewal request.
    pub last_relayed_authority: Option<Vec<u8>>,
    /// Forces a different grant echo in `ChannelReady`, for mismatch tests.
    pub ready_grant_override: Option<String>,
    /// Routed-source contract version advertised in `ChannelReady`. Zero
    /// keeps the legacy base contract.
    pub routing_version: u32,
    /// Routed-source contract version the device sent in `ChannelHello`.
    pub last_hello_routing_version: u32,
    /// Instances served by `ListSources`.
    pub sources: Vec<whalerein_proto::SourceInstance>,
    /// Visibility generation served with the catalog.
    pub visibility_generation: u64,
    /// Forces `ListSources` to fail with this code.
    pub list_sources_error: Option<ErrorCode>,
    /// Number of `ListSources` queries served.
    pub list_sources_calls: usize,
    /// Instance filter received by the latest `ListSessions`.
    pub last_list_sessions_instance: Option<String>,
    /// Page limit received by the latest `ListSessions`.
    pub last_list_sessions_limit: u32,
    /// Number of `ListSessions` queries served, including retried pages.
    pub list_sessions_calls: usize,
    /// Forces every `ListSessions` query carrying a cursor to fail with this
    /// code, so a caller cannot finish a multi-page traversal.
    pub session_cursor_error: Option<ErrorCode>,
    /// Forces the next `ListSessions` query carrying a cursor to fail with this
    /// code. A later traversal serves pages normally.
    pub session_cursor_error_once: Option<ErrorCode>,
    /// Serves a cursors that repeats in a two-page cycle, for termination
    /// guards.
    pub session_page_cursor_cycle: bool,
    /// When non-empty, `ListSessions` serves these pages in order using
    /// `page-{index}` cursors. Used to exercise multi-page listings.
    pub session_pages: Vec<Vec<whalerein_proto::SessionSummary>>,
    /// Rewrites the `instance_id` of rows served by `ListSessions` after the
    /// request filter has run, modelling a Host that crosses the requested
    /// Agent scope.
    pub session_scope_override: Option<String>,
    /// Cursor received by each `ListSessions` query, in call order (`None`
    /// when the client requested page one). Tests use this to prove the exact
    /// traversal/restart sequence rather than only a page-call count.
    pub list_sessions_cursors: Vec<Option<String>>,
    /// Instance selector received by the latest `ListModels`.
    pub last_list_models_instance: Option<String>,
    /// Instance selector received by the latest `SelectSessionModel`.
    pub last_select_model_instance: Option<String>,
    /// Overrides the Host receive advertisement in `ChannelReady`.
    pub channel_receive: Option<whalerein_proto::ReceiveAdvertisement>,
    /// Omits the Host receive advertisement to exercise the explicit failure.
    pub omit_channel_receive: bool,
    pub revoke_after_command: bool,
    pub drop_command_receipts: bool,
    /// Drop the HTTP response of every query submission, so the client sees a
    /// retryable transport failure instead of a Host answer.
    pub drop_query_responses: bool,
    /// Answer a `command_id` already admitted under another request id with
    /// the WebSocket receipt Access sends for a duplicate command identity:
    /// `status=rejected` for the new request id, naming the durable command id.
    pub reject_duplicate_command_receipts: bool,
    /// Number of duplicate-command submissions the fake Access rejected.
    pub duplicate_command_rejections: usize,
    /// Overrides the durable command id named by a duplicate rejection, to
    /// exercise the client's receipt identity check.
    pub duplicate_rejection_command_id_override: Option<String>,
    /// When set, the fake Access answers every WebSocket command, read and
    /// heartbeat with `503` plus `reason=quota_exhausted` and this hint.
    pub quota_block_retry_after_ms: Option<u32>,
    /// Lane frames answered with the quota status, including any retry.
    pub quota_blocked_frames: usize,
    pub omit_next_command_response_body: bool,
    pub command_receipt_status_override: Option<OnlineStatus>,
    pub commands_seen: usize,
    /// Query frames that reached the fake Host, including retries.
    pub query_attempts: usize,
    /// Channel identity observed for each query attempt.
    pub query_channels: Vec<Option<String>>,
    /// Answer the next query with this encrypted domain error code.
    pub query_error_once: Option<ErrorCode>,
    pub last_delivery_mode: Option<i32>,
    pub model_selection_available: bool,
    pub model_observed: Option<String>,
    pub session_create_supported: bool,
    /// Model a pre-#185 Host whose `ListSources` omits the new
    /// `SourceCapabilities.session_create` field even though
    /// `GetHostCapabilities` still advertises create support.
    pub omit_source_session_create: bool,
    pub session_fork_supported: bool,
    pub fork_reply: LifecycleReply,
    pub create_reply: LifecycleReply,
    /// Raw `LifecycleDisposition` value served in lifecycle receipts,
    /// including values newer than this build's enum.
    pub lifecycle_disposition_override: Option<i32>,
    pub fork_calls: usize,
    pub create_calls: usize,
    pub last_fork_parent: Option<String>,
    pub last_create_input: Option<whalerein_proto::CreateSession>,
    pub forked_children: Vec<(String, String)>,
    pub fail_get_session_for: Option<(String, ErrorCode)>,
    pub sessions: Vec<SessionSummary>,
    /// Approvals served by `ListApprovals`/`GetApproval` for host-1.
    pub approvals: Vec<whalerein_proto::Approval>,
    /// Approvals served for the optional host-2 identity.
    pub extra_host_approvals: Vec<whalerein_proto::Approval>,
    /// Forces `GetApproval` to fail with this code instead of answering.
    pub approval_error: Option<ErrorCode>,
    /// Forces the next `ListApprovals` query to fail once with this code.
    pub approval_list_error_once: Option<ErrorCode>,
    /// Host ids that actually served an approval query, in order.
    pub approval_queries: Vec<String>,
    /// Session filters received by `ListApprovals`, in order.
    pub approval_filters: Vec<String>,
    /// `(host id, approval id, decision)` recorded for each resolve command.
    pub approval_resolutions: Vec<(String, String, i32)>,
    /// Serve the stored approvals without applying `ListApprovals.session_id`.
    pub approval_filter_ignored: bool,
    /// Replace the served `Approval.approval_id`, for identity-mismatch tests.
    pub approval_id_override: Option<String>,
    /// Answer `ListApprovals` with an unrelated payload.
    pub wrong_approvals_payload: bool,
    pub history_messages: Vec<whalerein_proto::ConversationMessage>,
    /// Raw `HistorySource` value served in `HistoryPage`, including values
    /// newer than this build's enum.
    pub history_source: Option<i32>,
    /// Attachment occurrences served by this fake Host.
    pub attachment_objects: HashMap<(String, String), FakeAttachmentObject>,
    pub attachment_unsupported: bool,
    pub attachment_open_error: Option<ErrorCode>,
    /// Answer `OpenAttachment` with an unrelated payload variant.
    pub attachment_open_wrong_payload: bool,
    /// Answer `OpenAttachment` with an `OpenAttachmentResult` carrying no
    /// metadata body.
    pub attachment_open_missing_attachment: bool,
    pub attachment_open_calls: usize,
    pub attachment_open_delay_ms: u64,
    /// Emit the segmented STREAM object (7-byte nonce) instead of the legacy
    /// one-shot object (12-byte nonce).
    pub attachment_streaming: bool,
    /// Replace the declared plaintext SHA-256 for verification tests.
    pub attachment_plaintext_sha256: Option<Vec<u8>>,
    /// Truncate the framed ciphertext before deriving the reference. The
    /// reference then matches the short body while the frame stream is cut.
    pub attachment_truncate_ciphertext: Option<usize>,
    /// Delay before the relay object body is served.
    pub attachment_relay_delay_ms: u64,
    attachment_counter: usize,
    pub history_cut: String,
    /// Active content projection served with history pages.
    pub history_projection: String,
    /// Latest-first page size override; zero uses the request's max_messages.
    pub history_page_size: usize,
    /// Optional fixed Source positions for controlled observation tests.
    pub history_positions: HashMap<String, usize>,
    pub history_reverse_gate: Option<HistoryReadGate>,
    pending_history_gate: Option<tokio::sync::oneshot::Receiver<()>>,
    pub history_reverse_error: Option<ErrorCode>,
    /// Reply to an offline WebSocket query with a bare `HostOffline` status
    /// and no wire error code, so Core surfaces `host_offline` instead of the
    /// generic `unavailable`.
    pub pure_host_offline_reply: bool,
    /// Make the next `ReadHistory` query reply look like a bare offline Host
    /// answer, even while `host_online` is true.
    pub history_offline_once: bool,
    history_offline_reply: bool,
    pub history_empty_first_page: bool,
    pub history_watch_projection: Option<String>,
    pub history_forward_error: Option<ErrorCode>,
    /// Answer the next forward repair read (`after_cursor`) with an unrelated
    /// payload, modelling a newer/unknown response shape during repair.
    pub history_forward_wrong_payload: bool,
    pub history_advance: Option<(Vec<whalerein_proto::ConversationMessage>, String)>,
    /// Authoritative question descriptor served in `WatchReady`/refresh/state.
    pub question_descriptor: whalerein_proto::QuestionDescriptor,
    /// When set, these pages are served in order by `ListQuestions`.
    pub question_pages: std::collections::VecDeque<whalerein_proto::QuestionPage>,
    pub question_error: Option<ErrorCode>,
    pub question_phase: whalerein_proto::QuestionPhase,
    /// Raw `QuestionPhase` value served in an answer receipt, including values
    /// newer than this build's enum.
    pub question_receipt_phase_override: Option<i32>,
    /// Replace the served `QuestionBatch.session_id`, for scope-mismatch tests.
    pub question_session_override: Option<String>,
    /// Replace the served `QuestionBatch.batch_id`, for identity-mismatch tests.
    pub question_batch_override: Option<String>,
    pub question_cancellation_requested: bool,
    pub question_reads: usize,
    pub history_reads: usize,
    /// Requested byte bound for each online history read, in order.
    pub history_request_bytes: Vec<u32>,
    pub heartbeats: Vec<String>,
    pub pending_result_polls: usize,
    pub settled_command_status: OnlineStatus,
    pub settled_error_code: Option<ErrorCode>,
    /// Raw `CommandResult.status` value served by `GetCommandResult`,
    /// including values newer than this build's enum.
    pub settled_command_status_raw: Option<i32>,
    /// Raw `CommandResult.error_code` value served by `GetCommandResult`,
    /// including values newer than this build's enum.
    pub settled_error_code_raw: Option<i32>,
    /// Answer `GetCommandResult` with an unrelated payload variant, modelling
    /// a newer/unknown durable-result shape.
    pub get_command_result_wrong_payload: bool,
    pub request_traces: Vec<String>,
    pairing: Option<HandshakeSession>,
    /// One in-flight channel handshake per negotiation id. A Device retries an
    /// unchanged request (at-least-once HTTP) and may overlap handshakes for
    /// two channels, so state must be keyed by channel rather than consumed as
    /// a single slot.
    pending_noise: HashMap<String, HandshakeSession>,
    /// Completed handshake responses keyed by request id. Retrying a request
    /// must return the exact earlier response without advancing the responder.
    handshake_responses: HashMap<String, (OnlineStatus, Vec<u8>)>,
    channel: Option<SecureChannel>,
    device_id: Option<String>,
    requests: HashMap<String, RequestState>,
    command_results: HashMap<String, ResponsePayload>,
    /// Ciphertext served by the one authorized relay-object read, keyed by
    /// object id, with an optional response delay that simulates a stalled
    /// bulk transfer.
    pub relay_objects: HashMap<String, (Vec<u8>, u64)>,
    pub relay_object_reads: usize,
    /// Force the object-read route to answer with this status/code.
    pub relay_status_override: Option<(u16, ErrorCode)>,
    /// Serve bytes that do not match the reference digest or length.
    pub relay_tamper: bool,
    /// Serve only a prefix of the stored object while keeping the reference.
    pub relay_truncate_to: Option<usize>,
    /// Override the object reference expiry.
    pub object_expires_at_unix_ms: Option<i64>,
}

impl FakeHost {
    pub fn command_result_ids(&self) -> Vec<String> {
        self.command_results.keys().cloned().collect()
    }

    /// Seed a durable Host journal result without a local client submission,
    /// modelling a command that originated on another profile or device.
    pub fn seed_command_result(&mut self, command_id: &str, payload: ResponsePayload) {
        self.command_results.insert(command_id.to_owned(), payload);
    }

    pub fn set_query_unavailable(&mut self, value: bool) {
        self.query_error = value.then_some(ErrorCode::Unavailable);
    }

    pub fn put_attachment(&mut self, attachment: FakeAttachmentObject) {
        self.attachment_objects.insert(
            (
                attachment.session_id.clone(),
                attachment.attachment_ref.clone(),
            ),
            attachment,
        );
    }

    fn attachment_open(
        &mut self,
        open: whalerein_proto::OpenAttachment,
    ) -> Result<ResponsePayload, ErrorCode> {
        self.attachment_open_calls += 1;
        if self.attachment_open_delay_ms > 0 {
            self.pending_wait_delay_ms = self
                .pending_wait_delay_ms
                .max(self.attachment_open_delay_ms);
        }
        if let Some(code) = self.attachment_open_error.take() {
            return Err(code);
        }
        if self.attachment_unsupported {
            return Err(ErrorCode::UnsupportedCapability);
        }
        let session = open.session.ok_or(ErrorCode::InvalidArgument)?;
        if session.host_id != "host-1" {
            return Err(ErrorCode::Forbidden);
        }
        let key = (session.session_id.clone(), open.attachment_ref.clone());
        let attachment = match self.attachment_objects.get(&key).cloned() {
            Some(attachment) => attachment,
            None => {
                if self
                    .attachment_objects
                    .keys()
                    .any(|(_, reference)| reference == &open.attachment_ref)
                {
                    return Err(ErrorCode::Forbidden);
                }
                return Err(ErrorCode::NotFound);
            }
        };
        if self.attachment_open_wrong_payload {
            return Ok(ResponsePayload {
                payload: Some(whalerein_proto::response_payload::Payload::Pong(
                    whalerein_proto::Pong {
                        host_time_unix_ms: 1,
                    },
                )),
                ..Default::default()
            });
        }
        if self.attachment_open_missing_attachment {
            return Ok(ResponsePayload {
                payload: Some(
                    whalerein_proto::response_payload::Payload::OpenAttachmentResult(
                        whalerein_proto::OpenAttachmentResult { attachment: None },
                    ),
                ),
                ..Default::default()
            });
        }
        let plaintext_bytes = attachment
            .sealed
            .as_ref()
            .map_or(attachment.bytes.len() as u64, |sealed| {
                sealed.plaintext_bytes
            });
        if attachment.policy.max_total_bytes > 0
            && plaintext_bytes > attachment.policy.max_total_bytes
        {
            return Err(ErrorCode::PayloadTooLarge);
        }
        let (key, nonce, mut ciphertext, plaintext_sha256) =
            if let Some(sealed) = &attachment.sealed {
                (
                    sealed.key.clone(),
                    sealed.nonce.clone(),
                    sealed.ciphertext.clone(),
                    sealed.plaintext_sha256.clone(),
                )
            } else {
                let mut key = [7u8; 32];
                key[0] = (self.attachment_counter & 0xff) as u8;
                let (nonce, ciphertext) = if self.attachment_streaming {
                    let mut nonce = [9u8; 7];
                    nonce[0] = (self.attachment_counter & 0xff) as u8;
                    let aad = format!(
                        "whalerein/attachment/v4|{}|{}",
                        hex::encode(nonce),
                        attachment.bytes.len()
                    );
                    (
                        nonce.to_vec(),
                        encrypt_attachment_frames(&key, &nonce, aad.as_bytes(), &attachment.bytes),
                    )
                } else {
                    let mut nonce = [9u8; 12];
                    nonce[0] = (self.attachment_counter & 0xff) as u8;
                    let aad = format!(
                        "whalerein/attachment/v2|{}|{}",
                        open.attachment_ref,
                        attachment.bytes.len()
                    );
                    let cipher = ChaCha20Poly1305::new((&key).into());
                    let ciphertext = cipher
                        .encrypt(
                            Nonce::from_slice(&nonce),
                            AeadPayload {
                                msg: &attachment.bytes,
                                aad: aad.as_bytes(),
                            },
                        )
                        .unwrap();
                    (nonce.to_vec(), ciphertext)
                };
                let plaintext_sha256 = self
                    .attachment_plaintext_sha256
                    .clone()
                    .unwrap_or_else(|| Sha256::digest(&attachment.bytes).to_vec());
                (key.to_vec(), nonce, ciphertext, plaintext_sha256)
            };
        if let Some(keep) = self.attachment_truncate_ciphertext {
            ciphertext.truncate(keep.min(ciphertext.len()));
        }
        let ciphertext_sha = Sha256::digest(&ciphertext).to_vec();
        let object_id = hex::encode(&ciphertext_sha[..16]);
        self.relay_objects.insert(
            object_id.clone(),
            (ciphertext.clone(), self.attachment_relay_delay_ms),
        );
        self.attachment_counter += 1;
        let declared_size = attachment.metadata_size.unwrap_or(plaintext_bytes);
        let expires_at_unix_ms = self
            .object_expires_at_unix_ms
            .unwrap_or_else(|| crate::util::now_unix_ms() + 120_000);
        let object = (!attachment.transfer_only).then(|| whalerein_proto::AttachmentObject {
            object: Some(whalerein_proto::PayloadReference {
                object_id,
                owner_node_id: "access".into(),
                ciphertext_bytes: ciphertext.len() as u64,
                sha256: ciphertext_sha,
                expires_at_unix_ms,
                purpose: whalerein_proto::PayloadPurpose::AttachmentPart as i32,
            }),
            key,
            nonce,
            plaintext_sha256,
            plaintext_bytes,
        });
        let transfer_id = if attachment.transfer_only {
            "transfer-1".to_owned()
        } else {
            String::new()
        };
        Ok(ResponsePayload {
            payload: Some(
                whalerein_proto::response_payload::Payload::OpenAttachmentResult(
                    whalerein_proto::OpenAttachmentResult {
                        attachment: Some(whalerein_proto::AttachmentMetadata {
                            session: Some(session),
                            attachment_ref: open.attachment_ref,
                            media_type: attachment.media_type,
                            name: attachment.name,
                            size: declared_size,
                            policy: Some(attachment.policy),
                            transfer_id,
                            expires_at_unix_ms: crate::util::now_unix_ms() + 120_000,
                            object,
                        }),
                    },
                ),
            ),
            ..Default::default()
        })
    }

    /// Fail the next query with a channel-replaced signal so Core performs its
    /// one read retry on a freshly negotiated channel.
    pub fn replace_channel_once(&mut self) {
        self.query_error_once = Some(ErrorCode::ChannelReplaced);
    }

    pub fn new() -> Self {
        Self {
            identity: StaticIdentity::generate(),
            host_id: "host-1".into(),
            token: "one-time-token".into(),
            host_online: true,
            hide_primary_from_hosts: false,
            extra_host: false,
            extra_host_online: true,
            extra_host_session: "session-1".into(),
            revoked: false,
            expire_request_id: None,
            revoke_after_hosts: false,
            fail_revoke_before: false,
            drop_revoke_receipt: false,
            drop_pair_finish_once: false,
            pair_grant_id: "grant-1".into(),
            pair_finish_calls: 0,
            standalone_pairing_status: None,
            standalone_pair_status_calls: 0,
            standalone_finish_request: None,
            standalone_finish_reply: None,
            pair_hello_calls: 0,
            pair_hello_delay_ms: 0,
            hello_terminal_response: None,
            unconfirmed_pair_finish_status: None,
            committed_pair_finish_status: None,
            fence_pair_finish_once: false,
            fence_pair_finish_status: 409,
            saved_pair_finish: None,
            fail_hosts: false,
            forbid_hosts: false,
            hosts_delay_ms: 0,
            hosts_queries: 0,
            directory_display_name: "Studio Mac".into(),
            directory_connected_clients: 0,
            directory_os_family: "macos".into(),
            directory_status: None,
            directory_body: None,
            directory_delay_ms: 0,
            fail_pending_queue: false,
            pending_queue_session_override: None,
            pending_queue_wrong_payload: false,
            wrong_payload: false,
            query_error: None,
            query_status_raw: None,
            runtime_snapshot: None,
            legacy_capabilities_error: None,
            wait_timeouts: 0,
            wait_queries: 0,
            wait_last_timeout_ms: 0,
            wait_bad_id: false,
            wait_pending_input: Vec::new(),
            wait_reason: None,
            wait_omit_state: false,
            message_reply_state: None,
            message_reply_state_raw: None,
            message_reply_committed: None,
            message_reply_input: Vec::new(),
            message_reply_input_raw: None,
            wait_drop_channel_once: false,
            wait_replaced_once: false,
            wait_extra_replacements: 0,
            wait_source_unauthorized_once: false,
            wait_corrupt_source_error_once: false,
            wait_conflicting_source_error_once: false,
            wait_forged_success_once: false,
            wait_foreign_frame_once: false,
            corrupt_source_error: false,
            conflicting_source_error: false,
            forged_source_success: false,
            foreign_frame_error: false,
            wait_replace_at: 0,
            wait_unavailable_at: 0,
            fail_handshake_polls_after_replacement: false,
            fail_handshake_polls: false,
            handshake_completion_body: Vec::new(),
            version_check_error: None,
            wrong_version_check_payload: false,
            watch_start_error: None,
            watch_run_phase: None,
            version_checks: None,
            handshake_request_ids: HashSet::new(),
            pending_source_error: None,
            wait_ids: Vec::new(),
            wait_cancel_ids: Vec::new(),
            wait_timeout_values: Vec::new(),
            wait_receipt_delay_ms: 0,
            channel_receipt_delay_ms: 0,
            close_ws_after_next_handshake: false,
            channel_handshake_steps: 0,
            pending_wait_delay_ms: 0,
            drop_channel_after_command: false,
            reject_channel_handshakes: false,
            handshake_rejection: None,
            channel_capabilities: None,
            routing_version: crate::runtime::ROUTING_VERSION,
            last_hello_routing_version: 0,
            sources: vec![whalerein_proto::SourceInstance {
                agent_id: DEFAULT_FAKE_SOURCE_AGENT.into(),
                name: "DSH · default".into(),
                product: "dsh".into(),
                status: "ready".into(),
                checked: true,
                availability: whalerein_proto::SourceAvailability::SourceOnline as i32,
                ..Default::default()
            }],
            visibility_generation: 1,
            list_sources_error: None,
            list_sources_calls: 0,
            last_list_sessions_instance: None,
            last_list_sessions_limit: 0,
            list_sessions_calls: 0,
            session_cursor_error: None,
            session_cursor_error_once: None,
            session_page_cursor_cycle: false,
            session_pages: Vec::new(),
            session_scope_override: None,
            list_sessions_cursors: Vec::new(),
            last_list_models_instance: None,
            last_select_model_instance: None,
            last_hello_receive: None,
            last_hello_catalog_changed_events: false,
            last_hello_grant_id: String::new(),
            last_hello_scoped_authority: Vec::new(),
            pending_authorities: HashMap::new(),
            last_session_proof: None,
            authority_relay_calls: 0,
            session_proof_posts: 0,
            last_relayed_authority: None,
            ready_grant_override: None,
            channel_receive: None,
            omit_channel_receive: false,
            revoke_after_command: false,
            drop_command_receipts: false,
            drop_query_responses: false,
            reject_duplicate_command_receipts: false,
            duplicate_command_rejections: 0,
            duplicate_rejection_command_id_override: None,
            quota_block_retry_after_ms: None,
            quota_blocked_frames: 0,
            omit_next_command_response_body: false,
            command_receipt_status_override: None,
            commands_seen: 0,
            query_attempts: 0,
            query_channels: Vec::new(),
            query_error_once: None,
            last_delivery_mode: None,
            model_selection_available: true,
            model_observed: None,
            session_create_supported: false,
            omit_source_session_create: false,
            session_fork_supported: true,
            fork_reply: LifecycleReply::Ready {
                session_id: "forked-1".into(),
            },
            create_reply: LifecycleReply::Ready {
                session_id: "created-1".into(),
            },
            lifecycle_disposition_override: None,
            fork_calls: 0,
            create_calls: 0,
            last_fork_parent: None,
            last_create_input: None,
            forked_children: Vec::new(),
            fail_get_session_for: None,
            sessions: vec![fake_session_summary("session-1")],
            approvals: Vec::new(),
            extra_host_approvals: Vec::new(),
            approval_error: None,
            approval_list_error_once: None,
            approval_queries: Vec::new(),
            approval_filters: Vec::new(),
            approval_resolutions: Vec::new(),
            approval_filter_ignored: false,
            approval_id_override: None,
            wrong_approvals_payload: false,
            history_messages: vec![history_message("message-1", "x")],
            history_source: None,
            attachment_objects: HashMap::new(),
            attachment_unsupported: false,
            attachment_open_error: None,
            attachment_open_wrong_payload: false,
            attachment_open_missing_attachment: false,
            attachment_open_calls: 0,
            attachment_open_delay_ms: 0,
            attachment_streaming: true,
            attachment_plaintext_sha256: None,
            attachment_truncate_ciphertext: None,
            attachment_relay_delay_ms: 0,
            attachment_counter: 0,
            history_cut: "bookmark:committed".into(),
            history_projection: "projection-1".into(),
            history_page_size: 0,
            history_positions: HashMap::new(),
            history_reverse_gate: None,
            pending_history_gate: None,
            history_reverse_error: None,
            pure_host_offline_reply: false,
            history_offline_once: false,
            history_offline_reply: false,
            history_empty_first_page: false,
            history_watch_projection: None,
            history_forward_error: None,
            history_forward_wrong_payload: false,
            history_advance: None,
            question_descriptor: fake_question_descriptor(),
            question_pages: std::collections::VecDeque::new(),
            question_error: None,
            question_phase: whalerein_proto::QuestionPhase::QuestionContinued,
            question_receipt_phase_override: None,
            question_session_override: None,
            question_batch_override: None,
            question_cancellation_requested: true,
            question_reads: 0,
            history_reads: 0,
            history_request_bytes: Vec::new(),
            heartbeats: Vec::new(),
            pending_result_polls: 0,
            settled_command_status: OnlineStatus::Succeeded,
            settled_error_code: None,
            settled_command_status_raw: None,
            settled_error_code_raw: None,
            get_command_result_wrong_payload: false,
            request_traces: Vec::new(),
            pairing: None,
            pending_noise: HashMap::new(),
            handshake_responses: HashMap::new(),
            channel: None,
            device_id: None,
            requests: HashMap::new(),
            command_results: HashMap::new(),
            relay_objects: HashMap::new(),
            relay_object_reads: 0,
            relay_status_override: None,
            relay_tamper: false,
            relay_truncate_to: None,
            object_expires_at_unix_ms: None,
        }
    }

    pub fn handle(&mut self, request: MockRequest) -> MockResponse {
        // Route on the path only; pagination queries (for example
        // `/v1/hosts?offset=500`) belong to the handler's parameter handling.
        let path = request
            .path
            .split('?')
            .next()
            .unwrap_or(&request.path)
            .to_owned();
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        match (request.method.as_str(), segments.as_slice()) {
            ("GET", ["v1", "relay", "objects", object_id]) => {
                if !request
                    .headers
                    .get("authorization")
                    .is_some_and(|value| value.starts_with("Bearer "))
                {
                    return error_response(401, ErrorCode::Unauthorized, "unauthorized");
                }
                self.relay_object_reads += 1;
                if let Some((status, code)) = self.relay_status_override {
                    return error_response(status, code, "overridden");
                }
                match self.relay_objects.get(*object_id) {
                    Some((body, delay_ms)) => {
                        let body = if self.relay_tamper {
                            let mut body = body.clone();
                            match body.last_mut() {
                                Some(last) => *last ^= 1,
                                None => body.push(1),
                            }
                            body
                        } else {
                            body.clone()
                        };
                        let body = match self.relay_truncate_to {
                            Some(keep) => body[..keep.min(body.len())].to_vec(),
                            None => body,
                        };
                        MockResponse {
                            status: 200,
                            body,
                            delay_ms: *delay_ms,
                        }
                    }
                    None => error_response(404, ErrorCode::NotFound, "not found"),
                }
            }
            ("POST", ["v1", "pairing", "claims"]) => self.pairing_claim(&request.body),
            ("POST", ["v1", "enrollments", "devices", "pairing"]) => {
                // Cloud pairing claim: Central authorized the scope, Access
                // forwards the claim to this Host, exactly like the standalone
                // claim path but keyed by the Cloud prologue hash.
                #[derive(serde::Deserialize)]
                struct Pairing {
                    authorization: whalerein_proto::ExternalAuthorization,
                    claim: PairingClaimRequest,
                }
                let Ok(Pairing {
                    authorization: scope,
                    claim,
                }) = serde_json::from_slice(&request.body)
                else {
                    return error_response(
                        400,
                        ErrorCode::InvalidArgument,
                        "pairing payload invalid",
                    );
                };
                let host_key = hex::encode(self.identity.public_key());
                let device_key = hex::encode(
                    scope
                        .device_public_keys
                        .first()
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                );
                let fields = [
                    scope.issuer.as_str(),
                    &scope.audience,
                    &scope.workspace_id,
                    &scope.region_id,
                    &scope.enrollment_revision,
                    &scope.host_id,
                    &scope.device_id,
                    &scope.operation_id,
                    &host_key,
                    &device_key,
                ];
                let hash = crate::util::sha256_hex(
                    format!("whalerein/v1/cloud-pairing\n{}", fields.join("\n")).as_bytes(),
                );
                let original_host = std::mem::replace(&mut self.host_id, scope.host_id);
                let response = self.cloud_pair_claim(claim, &hash);
                self.host_id = original_host;
                response
            }
            ("GET", ["v1", "external", "hosts", _, "pairings", _operation]) => MockResponse::json(
                200,
                &serde_json::json!({"state": "ready", "grantId": self.pair_grant_id}),
            ),
            ("POST", ["v1", "hosts", host_id, "authority"]) => {
                // The handshake no longer relays through Access; only the
                // background renewal path does. Count it so tests can prove the
                // cold connect never takes it.
                if *host_id != self.host_id {
                    return error_response(404, ErrorCode::NotFound, "not found");
                }
                self.authority_relay_calls += 1;
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or_default();
                self.last_relayed_authority = body["authority"].as_str().and_then(|value| {
                    use base64::Engine as _;
                    base64::engine::general_purpose::URL_SAFE_NO_PAD
                        .decode(value)
                        .ok()
                });
                MockResponse::empty(200)
            }
            ("POST", ["v1", "sessions", _, "proof"]) => {
                // Retired in-band: the session proof now travels inside
                // SIGMA-I message 3. Count any straggler request so a test can
                // assert the cold path never posts one.
                self.session_proof_posts += 1;
                MockResponse::empty(200)
            }
            ("GET", ["v1", "hosts"]) => {
                self.hosts_queries += 1;
                if self.revoked {
                    return error_response(401, ErrorCode::Unauthorized, "unauthorized");
                }
                if self.forbid_hosts {
                    return error_response(403, ErrorCode::Forbidden, "forbidden");
                }
                if self.fail_hosts {
                    return error_response(503, ErrorCode::Unavailable, "unavailable");
                }
                let mut response = MockResponse::json(
                    200,
                    &HostList {
                        hosts: (!self.hide_primary_from_hosts)
                            .then(|| HostInfo {
                                host_id: self.host_id.clone(),
                                online: self.host_online,
                                protocol_version: PROTOCOL_VERSION,
                                fingerprint: crate::security::fingerprint(
                                    self.identity.public_key(),
                                )
                                .expect("fixture Host key"),
                                display_name: self.directory_display_name.clone(),
                                agent_count: self
                                    .sources
                                    .iter()
                                    .filter(|source| source.checked)
                                    .count() as u32,
                                connected_clients: self.directory_connected_clients,
                                summary_observed_at_unix_ms: 1_700_000_000_000,
                                ..Default::default()
                            })
                            .into_iter()
                            .chain(self.extra_host.then(|| {
                                HostInfo {
                                    host_id: "host-2".into(),
                                    online: self.extra_host_online,
                                    protocol_version: PROTOCOL_VERSION,
                                    fingerprint: crate::security::fingerprint(
                                        self.identity.public_key(),
                                    )
                                    .expect("fixture Host key"),
                                    ..Default::default()
                                }
                            }))
                            .collect(),
                    },
                );
                response.delay_ms = self.hosts_delay_ms;
                // Simulate a revocation that lands after discovery but before
                // the per-Host session listing resolves.
                if self.revoke_after_hosts {
                    self.revoke_after_hosts = false;
                    self.revoked = true;
                }
                response
            }
            ("GET", ["v1", "hosts", host_id, "directory"]) => {
                if *host_id != self.host_id
                    || request.headers.get("authorization")
                        != Some(&format!("Bearer {}", self.token))
                {
                    return error_response(404, ErrorCode::NotFound, "not found");
                }
                if let Some(status) = self.directory_status {
                    return error_response(status, ErrorCode::Unavailable, "unavailable");
                }
                let mut response = match &self.directory_body {
                    Some(body) => MockResponse {
                        status: 200,
                        body: body.clone(),
                        delay_ms: 0,
                    },
                    None => MockResponse::json(
                        200,
                        &HostDirectory {
                            host_id: (*host_id).to_owned(),
                            display_name: self.directory_display_name.clone(),
                            os_family: self.directory_os_family.clone(),
                        },
                    ),
                };
                response.delay_ms = self.directory_delay_ms;
                response
            }
            ("POST", ["v1", "hosts", host_id, "requests"]) => {
                self.host_request(host_id, &request.body)
            }
            ("POST", ["v1", "requests", request_id, "heartbeat"]) => {
                self.heartbeats.push((*request_id).to_owned());
                MockResponse::empty(204)
            }
            ("GET", ["v1", "requests", request_id]) => {
                if self.expire_request_id.as_deref() == Some(*request_id) {
                    return error_response(410, ErrorCode::Expired, "request expired");
                }
                match self.requests.get(*request_id) {
                    Some(state) => MockResponse::json(200, state),
                    None => error_response(404, ErrorCode::NotFound, "request not found"),
                }
            }
            ("DELETE", ["v1", "devices", device_id]) => {
                if self.revoked {
                    return error_response(401, ErrorCode::Unauthorized, "unauthorized");
                }
                if Some(*device_id) == self.device_id.as_deref() {
                    self.revoked = true;
                }
                MockResponse::empty(204)
            }
            _ => error_response(404, ErrorCode::NotFound, "route not found"),
        }
    }

    pub fn drop_channel(&mut self) {
        self.channel = None;
        self.pending_noise.clear();
    }

    fn lifecycle_receipt(
        &self,
        reply: &LifecycleReply,
        operation: &str,
        parent_session_id: Option<&str>,
    ) -> whalerein_proto::LifecycleReceipt {
        use whalerein_proto::{LifecycleDisposition, LifecycleReceipt};
        let parent = if operation == "fork" {
            parent_session_id.unwrap_or_default().to_owned()
        } else {
            String::new()
        };
        let mut receipt = LifecycleReceipt {
            operation: operation.into(),
            operation_id: format!("{operation}-operation-1"),
            ..Default::default()
        };
        match reply {
            LifecycleReply::Ready { session_id } => {
                receipt.session_id = session_id.clone();
                receipt.parent_session_id = parent;
                receipt.disposition = LifecycleDisposition::Ready as i32;
                receipt.phase = "COMPLETE".into();
            }
            LifecycleReply::Warning {
                session_id,
                warning_code,
                warning_detail,
            } => {
                receipt.session_id = session_id.clone();
                receipt.parent_session_id = parent;
                receipt.disposition = LifecycleDisposition::ReadyWithWarning as i32;
                receipt.warning_code = warning_code.clone();
                receipt.warning_detail = warning_detail.clone();
                receipt.phase = "ATTACH".into();
            }
            LifecycleReply::Failed {
                reason_code,
                retryable,
            } => {
                receipt.parent_session_id = parent;
                receipt.disposition = LifecycleDisposition::Failed as i32;
                receipt.reason_code = reason_code.clone();
                receipt.retryable = *retryable;
                receipt.phase = "PREFLIGHT".into();
            }
            LifecycleReply::Unknown {
                reason_code,
                reconcile_mode,
                reconcile_key,
            } => {
                receipt.parent_session_id = parent;
                receipt.disposition = LifecycleDisposition::Unknown as i32;
                receipt.reason_code = reason_code.clone();
                receipt.reconcile_mode = reconcile_mode.clone();
                receipt.reconcile_key = reconcile_key.clone().unwrap_or_default();
                receipt.phase = "NATIVE".into();
            }
        }
        if let Some(disposition) = self.lifecycle_disposition_override {
            receipt.disposition = disposition;
        }
        receipt
    }

    fn session_with_capabilities(&self, mut session: SessionSummary) -> SessionSummary {
        if let Some(capabilities) = session.source_capabilities.as_mut() {
            capabilities.model_selection = self.model_selection_available;
        }
        session
    }

    fn extra_host_summary(&self) -> SessionSummary {
        SessionSummary {
            session_id: self.extra_host_session.clone(),
            title: "test session".into(),
            cwd: "/work".into(),
            running: true,
            agent_available: true,
            source_capabilities: Some(whalerein_proto::SourceCapabilities {
                model_selection: self.model_selection_available,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn forked_child_summary(&self, session_id: &str) -> SessionSummary {
        let parent = self
            .forked_children
            .iter()
            .find(|(child, _)| child == session_id)
            .map(|(_, parent)| parent.clone());
        match parent {
            Some(parent) => SessionSummary {
                session_id: session_id.into(),
                title: "forked session".into(),
                cwd: "/work-child".into(),
                parent_session_id: parent,
                origin: "fork".into(),
                instance_id: "test-agent".into(),
                source_capabilities: Some(whalerein_proto::SourceCapabilities {
                    session_fork: self.session_fork_supported,
                    ..Default::default()
                }),
                ..Default::default()
            },
            None => fake_session_summary(session_id),
        }
    }

    pub fn channel_id(&self) -> Option<String> {
        self.channel
            .as_ref()
            .map(|channel| channel.channel_id().to_owned())
    }

    pub fn device_id(&self) -> Option<String> {
        self.device_id.clone()
    }

    pub fn request_mut(&mut self, request_id: &str) -> Option<&mut RequestState> {
        self.requests.get_mut(request_id)
    }

    pub fn last_request(&self) -> Option<&RequestState> {
        self.requests.values().next()
    }

    fn pairing_claim(&mut self, body: &[u8]) -> MockResponse {
        let claim: PairingClaimRequest = match serde_json::from_slice(body) {
            Ok(claim) => claim,
            Err(_) => return error_response(400, ErrorCode::InvalidArgument, "bad claim"),
        };
        if claim.token != self.token {
            return error_response(401, ErrorCode::Unauthorized, "invalid token");
        }
        if self.standalone_pairing_status.is_some() {
            let phase = PairingPhase::try_from(claim.phase).unwrap_or_default();
            if phase == PairingPhase::Finish
                && self.standalone_finish_request.as_ref() != Some(&claim)
            {
                let response =
                    self.pairing_claim_with_hash(claim.clone(), &sha256_hex(self.token.as_bytes()));
                if response.status != 200 {
                    return response;
                }
                self.standalone_finish_request = Some(claim.clone());
                self.standalone_finish_reply = serde_json::from_slice(&response.body).ok();
            }
            if matches!(phase, PairingPhase::Finish | PairingPhase::Status) {
                let mut exact_finish = claim.clone();
                exact_finish.phase = PairingPhase::Finish as i32;
                if self.standalone_finish_request.as_ref() != Some(&exact_finish) {
                    return error_response(403, ErrorCode::Forbidden, "claim proof mismatch");
                }
                if phase == PairingPhase::Status {
                    self.standalone_pair_status_calls += 1;
                }
                let status = self.standalone_pairing_status.unwrap();
                let mut reply = self.standalone_finish_reply.clone().unwrap();
                reply.phase = phase as i32;
                reply.status = status as i32;
                reply.expires_at_unix_ms = crate::util::now_unix_ms() + 10_000;
                if status != whalerein_proto::PairingClaimStatus::Committed {
                    reply.device_token.clear();
                    reply.device_public_key.clear();
                    reply.grant_id.clear();
                }
                return MockResponse::json(200, &reply);
            }
        }
        self.pairing_claim_with_hash(claim, &sha256_hex(self.token.as_bytes()))
    }

    pub fn cloud_pair_claim(&mut self, claim: PairingClaimRequest, hash: &str) -> MockResponse {
        self.pairing_claim_with_hash(claim, hash)
    }

    fn pairing_claim_with_hash(
        &mut self,
        claim: PairingClaimRequest,
        token_hash: &str,
    ) -> MockResponse {
        self.device_id = Some(claim.device_id.clone());
        match PairingPhase::try_from(claim.phase).unwrap_or_default() {
            PairingPhase::Hello => {
                let prologue = pairing_prologue(&self.host_id, token_hash, &claim.claim_id);
                let mut noise = match HandshakeSession::responder(&self.identity, &prologue) {
                    Ok(noise) => noise,
                    Err(_) => return error_response(500, ErrorCode::Internal, "noise failed"),
                };
                let payload = match noise.read(&claim.handshake_message) {
                    Ok(payload) => payload,
                    Err(_) => return error_response(400, ErrorCode::InvalidArgument, "bad msg1"),
                };
                let hello = match PairingHello::decode(payload.as_slice()) {
                    Ok(hello) => hello,
                    Err(_) => return error_response(400, ErrorCode::InvalidArgument, "bad hello"),
                };
                let reply = PairingHelloReply {
                    host_id: self.host_id.clone(),
                    device_id: hello.device_id.clone(),
                    protocol_version: PROTOCOL_VERSION,
                    capabilities: Some(default_capabilities()),
                    host_nonce: "host-nonce".into(),
                };
                let message = match noise.write(&reply.encode_to_vec()) {
                    Ok(message) => message,
                    Err(_) => return error_response(500, ErrorCode::Internal, "noise failed"),
                };
                self.pairing = Some(noise);
                MockResponse::json(
                    200,
                    &PairingClaimResponse {
                        claim_id: claim.claim_id,
                        host_id: self.host_id.clone(),
                        phase: PairingPhase::Hello as i32,
                        handshake_message: message,
                        host_public_key: self.identity.public_key()[..32].to_vec(),
                        host_pq_public_key: self.identity.public_key()[32..].to_vec(),
                        host_fingerprint: crate::security::fingerprint(self.identity.public_key())
                            .expect("fixture Host key"),
                        device_id: claim.device_id,
                        protocol_version: PROTOCOL_VERSION,
                        ..Default::default()
                    },
                )
            }
            PairingPhase::Finish => {
                self.pair_finish_calls += 1;
                let mut noise = match self.pairing.take() {
                    Some(noise) => noise,
                    None => return error_response(409, ErrorCode::Conflict, "no hello"),
                };
                let payload = match noise.read(&claim.handshake_message) {
                    Ok(payload) => payload,
                    Err(_) => return error_response(400, ErrorCode::InvalidArgument, "bad msg3"),
                };
                if PairingFinish::decode(payload.as_slice()).is_err() {
                    return error_response(400, ErrorCode::InvalidArgument, "bad finish");
                }
                self.revoked = false;
                MockResponse::json(
                    200,
                    &PairingClaimResponse {
                        claim_id: claim.claim_id,
                        host_id: self.host_id.clone(),
                        phase: PairingPhase::Finish as i32,
                        device_id: claim.device_id,
                        device_token: claim.device_token.clone(),
                        device_public_key: noise.remote_static().unwrap()[..32].to_vec(),
                        device_pq_public_key: noise.remote_static().unwrap()[32..].to_vec(),
                        protocol_version: PROTOCOL_VERSION,
                        grant_id: self.pair_grant_id.clone(),
                        status: whalerein_proto::PairingClaimStatus::Committed as i32,
                        ..Default::default()
                    },
                )
            }
            _ => error_response(400, ErrorCode::InvalidArgument, "bad phase"),
        }
    }

    fn host_request(&mut self, host_id: &str, body: &[u8]) -> MockResponse {
        let request: HostRequest = match serde_json::from_slice(body) {
            Ok(request) => request,
            Err(_) => return error_response(400, ErrorCode::InvalidArgument, "bad request"),
        };
        if request.kind == RequestKind::Handshake as i32 {
            self.handshake_request_ids
                .insert(request.request_id.clone());
        }
        self.request_traces.push(request.trace_id.clone());
        if host_id != self.host_id && !(self.extra_host && host_id == "host-2") {
            return error_response(404, ErrorCode::NotFound, "unknown host");
        }
        if self.revoked {
            return error_response(403, ErrorCode::Forbidden, "device revoked");
        }
        if !self.host_online || (host_id == "host-2" && !self.extra_host_online) {
            let state = RequestState {
                request_id: request.request_id.clone(),
                host_id: host_id.into(),
                device_id: request.device_id.clone(),
                status: OnlineStatus::HostOffline as i32,
                command_id: request.command_id.clone(),
                payload_digest: request.payload_digest.clone(),
                expires_at_unix_ms: request.expires_at_unix_ms,
                ..Default::default()
            };
            self.requests.insert(request.request_id.clone(), state);
            return MockResponse::json(
                200,
                &RequestReceipt {
                    request_id: request.request_id,
                    status: OnlineStatus::HostOffline as i32,
                    command_id: request.command_id,
                    expires_at_unix_ms: request.expires_at_unix_ms,
                    error_code: 0,
                },
            );
        }
        if request.kind == RequestKind::Command as i32 {
            if sha256(&request.body).to_vec() != request.payload_digest {
                return error_response(
                    409,
                    ErrorCode::PayloadDigestMismatch,
                    "payload digest mismatch",
                );
            }
            if let Some(existing) = self
                .requests
                .values()
                .find(|state| state.command_id == request.command_id)
            {
                if existing.payload_digest != request.payload_digest {
                    return error_response(
                        409,
                        ErrorCode::PayloadDigestMismatch,
                        "payload digest mismatch",
                    );
                }
                return MockResponse::json(
                    200,
                    &RequestReceipt {
                        request_id: existing.request_id.clone(),
                        status: OnlineStatus::Received as i32,
                        command_id: existing.command_id.clone(),
                        expires_at_unix_ms: existing.expires_at_unix_ms,
                        error_code: 0,
                    },
                );
            }
        }

        let mut error_code = 0;
        let (status, result_body) = match RequestKind::try_from(request.kind).unwrap_or_default() {
            RequestKind::Handshake => {
                if let Some(code) = self.handshake_rejection {
                    error_code = code as i32;
                    (OnlineStatus::Rejected, Vec::new())
                } else {
                    match self.handshake(&request) {
                        Ok((status, body)) => (status, body),
                        Err(code) => return error_response(400, code, "handshake failed"),
                    }
                }
            }
            RequestKind::Query => match self.query(&request) {
                Ok(mut body) => {
                    if let Some(code) = self.pending_source_error.take() {
                        if self.forged_source_success {
                            self.forged_source_success = false;
                            (OnlineStatus::Succeeded, body)
                        } else {
                            if self.foreign_frame_error {
                                self.foreign_frame_error = false;
                                let mut frame =
                                    whalerein_proto::EncryptedFrame::decode(body.as_slice())
                                        .unwrap();
                                frame.channel_id = "foreign-channel".into();
                                body = frame.encode_to_vec();
                                error_code = ErrorCode::ChannelReplaced as i32;
                            } else if self.corrupt_source_error {
                                self.corrupt_source_error = false;
                                if let Some(byte) = body.last_mut() {
                                    *byte ^= 1;
                                }
                                error_code = ErrorCode::ChannelReplaced as i32;
                            } else if self.conflicting_source_error {
                                self.conflicting_source_error = false;
                                error_code = ErrorCode::ChannelReplaced as i32;
                            } else {
                                error_code = code as i32;
                            }
                            (OnlineStatus::Failed, body)
                        }
                    } else {
                        (OnlineStatus::Succeeded, body)
                    }
                }
                Err(code) => {
                    error_code = code as i32;
                    (OnlineStatus::Rejected, Vec::new())
                }
            },
            RequestKind::Command => match self.command(&request) {
                Ok((status, body)) => (status, body),
                Err(code) => return error_response(400, code, "command failed"),
            },
            _ => return error_response(400, ErrorCode::InvalidArgument, "unsupported kind"),
        };

        let state_status = if request.kind == RequestKind::Query as i32 {
            self.query_status_raw.unwrap_or(status as i32)
        } else {
            status as i32
        };
        let state = RequestState {
            request_id: request.request_id.clone(),
            host_id: host_id.into(),
            device_id: request.device_id.clone(),
            status: state_status,
            command_id: request.command_id.clone(),
            payload_digest: request.payload_digest.clone(),
            result_body,
            error_code,
            expires_at_unix_ms: request.expires_at_unix_ms,
            channel_id: request.channel_id.clone(),
            ..Default::default()
        };
        self.requests.insert(request.request_id.clone(), state);
        let mut response = MockResponse::json(
            200,
            &RequestReceipt {
                request_id: request.request_id,
                status: if request.kind == RequestKind::Command as i32 {
                    self.command_receipt_status_override
                        .unwrap_or(OnlineStatus::Received) as i32
                } else {
                    OnlineStatus::Received as i32
                },
                command_id: request.command_id,
                expires_at_unix_ms: request.expires_at_unix_ms,
                error_code: 0,
            },
        );
        response.delay_ms = if request.kind == RequestKind::Handshake as i32 {
            std::mem::take(&mut self.channel_receipt_delay_ms)
        } else {
            std::mem::take(&mut self.pending_wait_delay_ms)
        };
        response
    }

    /// Verify the SIGMA-I message-3 payload against the authority staged by
    /// message 1, mirroring the production Host rule.
    ///
    /// A hello that carried a `ScopedAuthority` requires a `ChannelFinish` whose
    /// `SessionProof` verifies over the canonical Host contract with the staged
    /// `session_proof_public_key`. A hello that staged nothing (standalone or
    /// legacy) requires the empty payload and never gates on a proof. The fake
    /// host records the accepted proof so tests can assert on it.
    fn accept_channel_finish(
        &mut self,
        request: &HostRequest,
        payload: &[u8],
        pre_finish_transcript_hash: &[u8; 32],
    ) -> Result<(), ErrorCode> {
        let staged = self.pending_authorities.remove(&request.channel_id);
        if payload.is_empty() {
            return if staged.is_none() {
                Ok(())
            } else {
                // The staged permit is only usable behind an in-band proof.
                Err(ErrorCode::Unauthorized)
            };
        }
        if staged.is_none() {
            // A proof without a staged authority can never verify.
            return Err(ErrorCode::Unauthorized);
        }
        let finish = whalerein_proto::ChannelFinish::decode(payload)
            .map_err(|_| ErrorCode::InvalidArgument)?;
        let proof = whalerein_proto::SessionProof::decode(finish.session_proof.as_slice())
            .map_err(|_| ErrorCode::InvalidArgument)?;
        let staged = staged.expect("checked above");
        if proof.session_id != staged.session_id
            || proof.host_id != request.host_id
            || proof.device_id != request.device_id
            || proof.channel_id != request.channel_id
            // The proof must bind the handshake's own `h_msg2`. `h_final` and
            // any other transcript hash are rejected exactly like the Host.
            || proof.transcript_hash.as_slice() != pre_finish_transcript_hash.as_slice()
        {
            return Err(ErrorCode::Unauthorized);
        }
        // The signed window must be the Cloud-signed permit window: the proof
        // can never outlive the authority the Host staged with message 1.
        if proof.expires_at_unix_ms <= proof.issued_at_unix_ms
            || proof.issued_at_unix_ms < staged.issued_at_unix_ms
            || proof.expires_at_unix_ms > staged.expires_at_unix_ms
            || proof.expires_at_unix_ms <= crate::util::now_unix_ms()
        {
            return Err(ErrorCode::Unauthorized);
        }
        let transcript_hash: [u8; 32] = proof
            .transcript_hash
            .as_slice()
            .try_into()
            .map_err(|_| ErrorCode::InvalidArgument)?;
        let input = crate::access::http::session_proof_input(
            &proof.session_id,
            &proof.host_id,
            &proof.device_id,
            &proof.channel_id,
            &transcript_hash,
            proof.issued_at_unix_ms,
            proof.expires_at_unix_ms,
        );
        let public_key = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ED25519,
            staged.session_proof_public_key.as_slice(),
        );
        public_key
            .verify(input.as_bytes(), &proof.signature)
            .map_err(|_| ErrorCode::Unauthorized)?;
        self.last_session_proof = Some(proof);
        Ok(())
    }

    fn handshake(&mut self, request: &HostRequest) -> Result<(OnlineStatus, Vec<u8>), ErrorCode> {
        // An at-least-once retry of the same request must observe the exact
        // response the Host already produced, not re-enter the responder state
        // machine. This also keeps a lost receipt from advancing the handshake.
        if let Some(response) = self.handshake_responses.get(&request.request_id) {
            return Ok(response.clone());
        }
        self.channel_handshake_steps += 1;
        if self.reject_channel_handshakes {
            return Err(ErrorCode::Unauthorized);
        }
        let prologue = channel_prologue(&request.host_id, &request.device_id, &request.channel_id);
        if let Some(mut noise) = self.pending_noise.remove(&request.channel_id) {
            // The production Host verifies the in-band proof against the hash
            // it computed itself (`h_msg2`), so the fixture must do the same:
            // a regression that signs `h_final` or any other hash has to fail
            // here instead of passing Core CI and failing only in e2e.
            let pre_finish = noise
                .pre_finish_transcript_hash()
                .ok_or(ErrorCode::Internal)?;
            let payload = noise
                .read(&request.body)
                .map_err(|_| ErrorCode::InvalidArgument)?;
            self.accept_channel_finish(request, &payload, &pre_finish)?;
            let split = noise.split_keys().map_err(|_| ErrorCode::Internal)?;
            self.channel = Some(
                SecureChannel::from_split(
                    split,
                    &request.channel_id,
                    &request.host_id,
                    &request.device_id,
                )
                .map_err(|_| ErrorCode::Internal)?,
            );
            if let Some(channel) = self.channel.as_ref() {
                channel.publish_state_for_test();
            }
            let response = (
                OnlineStatus::Succeeded,
                self.handshake_completion_body.clone(),
            );
            self.handshake_responses
                .insert(request.request_id.clone(), response.clone());
            return Ok(response);
        }

        let mut noise = HandshakeSession::responder(&self.identity, &prologue)
            .map_err(|_| ErrorCode::Internal)?;
        let payload = noise
            .read(&request.body)
            .map_err(|_| ErrorCode::InvalidArgument)?;
        let hello =
            ChannelHello::decode(payload.as_slice()).map_err(|_| ErrorCode::InvalidArgument)?;
        self.last_hello_receive = hello.receive;
        self.last_hello_catalog_changed_events = hello.catalog_changed_events;
        self.last_hello_grant_id = hello.grant_id.clone();
        self.last_hello_routing_version = hello.routing_version;
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(ErrorCode::ProtocolVersionIncompatible);
        }
        self.last_hello_scoped_authority = hello.scoped_authority.clone();
        // The Host stages the Cloud-signed authority atomically with message 1.
        // An empty field is the standalone/legacy case and stages nothing.
        if !hello.scoped_authority.is_empty() {
            let authority =
                whalerein_proto::ScopedAuthority::decode(hello.scoped_authority.as_slice())
                    .map_err(|_| ErrorCode::InvalidArgument)?;
            if authority.host_id != request.host_id
                || authority.device_id != request.device_id
                || authority.session_id.is_empty()
                || authority.session_proof_public_key.len() != 32
                || authority.signature.is_empty()
            {
                return Err(ErrorCode::Unauthorized);
            }
            self.pending_authorities
                .insert(request.channel_id.clone(), authority);
        }
        let ready = ChannelReady {
            host_id: request.host_id.clone(),
            device_id: request.device_id.clone(),
            protocol_version: PROTOCOL_VERSION,
            capabilities: Some(
                self.channel_capabilities
                    .clone()
                    .unwrap_or_else(default_capabilities),
            ),
            host_nonce: "host-channel-nonce".into(),
            receive: if self.omit_channel_receive {
                None
            } else {
                Some(self.channel_receive.unwrap_or_else(|| {
                    crate::access::transport::TransportBudget::default()
                        .advertisement(1)
                        .expect("fixture receive advertisement")
                }))
            },
            // A new Host echoes the grant it verified; the fixture can force a
            // mismatch to exercise the Device-side check.
            grant_id: self
                .ready_grant_override
                .clone()
                .unwrap_or_else(|| hello.grant_id.clone()),
            routing_version: self.routing_version,
        };
        let message = noise
            .write(&ready.encode_to_vec())
            .map_err(|_| ErrorCode::Internal)?;
        self.pending_noise.insert(request.channel_id.clone(), noise);
        let response = (OnlineStatus::Succeeded, message);
        self.handshake_responses
            .insert(request.request_id.clone(), response.clone());
        Ok(response)
    }

    fn query(&mut self, request: &HostRequest) -> Result<Vec<u8>, ErrorCode> {
        self.query_attempts += 1;
        self.query_channels.push(self.channel_id());
        if let Some(code) = self.query_error {
            return Err(code);
        }
        let channel = self.channel.clone().ok_or(ErrorCode::Unauthorized)?;
        let aad = crate::security::RequestAad {
            request_id: &request.request_id,
            host_id: &request.host_id,
            device_id: &request.device_id,
            kind: RequestKind::Query,
            command_id: "",
            expires_at_unix_ms: request.expires_at_unix_ms,
        };
        let frame =
            crate::security::decode_frame(&request.body).map_err(|_| ErrorCode::InvalidArgument)?;
        let plaintext = channel
            .peer_view()
            .open_request(&aad, &frame)
            .map_err(|_| ErrorCode::InvalidArgument)?;
        let payload = whalerein_proto::RequestPayload::decode(plaintext.as_slice())
            .map_err(|_| ErrorCode::InvalidArgument)?;
        let response = match self.query_error_once.take() {
            Some(code) => ResponsePayload {
                error_code: code as i32,
                error_detail: "channel replaced".into(),
                ..Default::default()
            },
            None => self.respond(payload, &request.host_id)?,
        };
        let sealed = channel
            .peer_view()
            .seal_request(&aad, &response.encode_to_vec())
            .map_err(|_| ErrorCode::Internal)?;
        Ok(sealed.encode_to_vec())
    }

    /// Apply test-only scope/identity overrides to one served question batch.
    fn with_question_overrides(
        &self,
        mut batch: whalerein_proto::QuestionBatch,
    ) -> whalerein_proto::QuestionBatch {
        if let Some(session) = &self.question_session_override {
            batch.session_id = session.clone();
        }
        if let Some(batch_id) = &self.question_batch_override {
            batch.batch_id = batch_id.clone();
        }
        batch
    }

    fn respond(
        &mut self,
        payload: whalerein_proto::RequestPayload,
        host_id: &str,
    ) -> Result<ResponsePayload, ErrorCode> {
        use whalerein_proto::request_payload::Payload;
        if self.wrong_payload {
            if let Some(payload) = payload.payload.as_ref() {
                if !matches!(payload, Payload::Ping(_)) {
                    return Ok(ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::Pong(
                            whalerein_proto::Pong {
                                host_time_unix_ms: 1,
                            },
                        )),
                        ..Default::default()
                    });
                }
            }
        }
        let response = match payload.payload {
            Some(Payload::ListSessions(list)) => {
                self.list_sessions_calls += 1;
                self.last_list_sessions_limit = list.limit;
                self.last_list_sessions_instance = list.instance_id.clone();
                self.list_sessions_cursors.push(list.cursor.clone());
                let has_cursor = list
                    .cursor
                    .as_deref()
                    .is_some_and(|cursor| !cursor.is_empty());
                if has_cursor {
                    if let Some(code) = self.session_cursor_error {
                        return Err(code);
                    }
                    if let Some(code) = self.session_cursor_error_once.take() {
                        return Err(code);
                    }
                }
                if self.session_page_cursor_cycle {
                    // Walk a two-page cursor cycle: page one hands out `a`, the
                    // page at `a` hands out `b`, and the page at `b` hands out
                    // `a` again. A terminating client must refuse the repeat
                    // instead of serving pages forever.
                    let next = match list.cursor.as_deref() {
                        None => "page-cycle-a",
                        Some("page-cycle-a") => "page-cycle-b",
                        _ => "page-cycle-a",
                    };
                    let sessions = self
                        .sessions
                        .iter()
                        .cloned()
                        .map(|session| self.session_with_capabilities(session))
                        .collect();
                    return Ok(ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::SessionList(
                            SessionList {
                                sessions,
                                next_cursor: Some(next.to_owned()),
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    });
                }
                if !self.session_pages.is_empty() {
                    let index = list
                        .cursor
                        .as_deref()
                        .and_then(|cursor| cursor.strip_prefix("page-"))
                        .and_then(|index| index.parse::<usize>().ok())
                        .unwrap_or(0)
                        .min(self.session_pages.len() - 1);
                    let mut sessions: Vec<whalerein_proto::SessionSummary> = self.session_pages
                        [index]
                        .iter()
                        .cloned()
                        .map(|session| self.session_with_capabilities(session))
                        .collect();
                    sort_wire_sessions(&mut sessions);
                    if let Some(agent_id) = self.session_scope_override.as_deref() {
                        for session in &mut sessions {
                            session.instance_id = agent_id.to_owned();
                        }
                    }
                    let next = (index + 1 < self.session_pages.len())
                        .then(|| format!("page-{}", index + 1));
                    return Ok(ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::SessionList(
                            SessionList {
                                sessions,
                                next_cursor: next,
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    });
                }
                // The unified Host aggregates every checked Agent when no
                // instance is named; it never demands a selection for listing.
                let mut sessions: Vec<whalerein_proto::SessionSummary> = if host_id == "host-2" {
                    vec![self.extra_host_summary()]
                } else {
                    self.sessions
                        .clone()
                        .into_iter()
                        .filter(|session| {
                            list.instance_id
                                .as_deref()
                                .is_none_or(|id| id.is_empty() || session.instance_id == id)
                        })
                        .map(|session| self.session_with_capabilities(session))
                        .collect()
                };
                // Mimic the unified Host's deterministic order: active first,
                // then most recent, then stable id.
                sort_wire_sessions(&mut sessions);
                if let Some(agent_id) = self.session_scope_override.as_deref() {
                    for session in &mut sessions {
                        session.instance_id = agent_id.to_owned();
                    }
                }
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::SessionList(
                        SessionList {
                            next_cursor: None,
                            archived_count: sessions
                                .iter()
                                .filter(|session| session.archived)
                                .count() as u32,
                            workspaces: Vec::new(),
                            sessions,
                        },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::ListSources(_)) => {
                if let Some(code) = self.list_sources_error {
                    return Err(code);
                }
                self.list_sources_calls += 1;
                let instances = self
                    .sources
                    .iter()
                    .cloned()
                    .map(|mut instance| {
                        let caps = instance.capabilities.get_or_insert_with(Default::default);
                        caps.model_catalog = self.model_selection_available;
                        caps.model_read = self.model_selection_available;
                        caps.session_create =
                            self.session_create_supported && !self.omit_source_session_create;
                        instance
                    })
                    .collect();
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::SourceCatalog(
                        whalerein_proto::SourceCatalog {
                            visibility_generation: self.visibility_generation,
                            instances,
                            routing_version: self.routing_version,
                        },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::GetRuntimeSnapshot(_)) => ResponsePayload {
                payload: Some(whalerein_proto::response_payload::Payload::RuntimeSnapshot(
                    whalerein_proto::RuntimeSnapshotView {
                        snapshot: self
                            .runtime_snapshot
                            .clone()
                            .unwrap_or_else(default_runtime_snapshot_json),
                    },
                )),
                ..Default::default()
            },
            Some(Payload::GetSession(get)) => {
                if let Some((id, code)) = &self.fail_get_session_for {
                    if id == &get.session_id {
                        return Err(*code);
                    }
                }
                let summary = if host_id == "host-2" {
                    self.extra_host_summary()
                } else {
                    let session = self
                        .sessions
                        .iter()
                        .find(|session| session.session_id == get.session_id)
                        .cloned()
                        .unwrap_or_else(|| self.forked_child_summary(&get.session_id));
                    self.session_with_capabilities(session)
                };
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::SessionInfo(
                        summary,
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::ReadPendingQueue(_)) if self.fail_pending_queue => {
                return Err(ErrorCode::Unavailable);
            }
            Some(Payload::ReadPendingQueue(_)) if self.pending_queue_wrong_payload => {
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::Pong(
                        whalerein_proto::Pong {
                            host_time_unix_ms: 1,
                        },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::ReadPendingQueue(read)) => ResponsePayload {
                payload: Some(whalerein_proto::response_payload::Payload::PendingQueue(
                    whalerein_proto::PendingQueue {
                        session_id: self
                            .pending_queue_session_override
                            .clone()
                            .unwrap_or(read.session_id),
                        available: true,
                        running: true,
                        items: vec![whalerein_proto::PendingQueueItem {
                            item_id: "queue-1".into(),
                            placement: whalerein_proto::QueuePlacement::Queued as i32,
                            blocks: vec![whalerein_proto::ContentBlock {
                                block_id: "text".into(),
                                content: Some(whalerein_proto::content_block::Content::Text(
                                    whalerein_proto::TextContent {
                                        text: "fixture".into(),
                                    },
                                )),
                            }],
                            actions: vec![
                                whalerein_proto::QueueAction::Edit as i32,
                                whalerein_proto::QueueAction::Remove as i32,
                            ],
                            ..Default::default()
                        }],
                    },
                )),
                ..Default::default()
            },
            Some(Payload::ListQuestions(list)) => {
                self.question_reads += 1;
                if let Some(code) = self.question_error {
                    return Err(code);
                }
                let page = self.question_pages.pop_front().unwrap_or_else(|| {
                    whalerein_proto::QuestionPage {
                        batches: vec![self.with_question_overrides(fake_question(
                            &list.session_id,
                            self.question_phase,
                        ))],
                        next_cursor: String::new(),
                        stamp: self
                            .question_descriptor
                            .stamp
                            .clone()
                            .or_else(|| Some(fake_question_stamp())),
                        complete: true,
                    }
                });
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::QuestionPage(
                        page,
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::GetQuestion(get)) if get.batch_id != "batch-1" => {
                return Err(ErrorCode::NotFound);
            }
            Some(Payload::GetQuestion(get)) => ResponsePayload {
                payload: Some(whalerein_proto::response_payload::Payload::QuestionBatch(
                    self.with_question_overrides(fake_question(
                        &get.session_id,
                        self.question_phase,
                    )),
                )),
                ..Default::default()
            },
            Some(Payload::CancelQuestionAnswer(_)) => ResponsePayload {
                payload: Some(
                    whalerein_proto::response_payload::Payload::QuestionCancelReceipt(
                        whalerein_proto::QuestionCancelReceipt {
                            cancellation_requested: self.question_cancellation_requested,
                        },
                    ),
                ),
                ..Default::default()
            },
            Some(Payload::ReadMessageReply(read)) => {
                let state = self
                    .message_reply_state
                    .unwrap_or(whalerein_proto::MessageReplyState::MessageReplyCommitted);
                let committed =
                    if state == whalerein_proto::MessageReplyState::MessageReplyCommitted {
                        Some(self.message_reply_committed.clone().unwrap_or_else(|| {
                            whalerein_proto::CommittedMessageRef {
                                session: Some(whalerein_proto::SessionKey {
                                    host_id: "host-1".into(),
                                    session_id: read.session_id.clone(),
                                }),
                                message_id: read.submitted_message_id.clone(),
                                source_locator: format!("locator:{}", read.submitted_message_id),
                                projection_id: self.history_projection.clone(),
                            }
                        }))
                    } else {
                        None
                    };
                let pending_input =
                    if state == whalerein_proto::MessageReplyState::MessageReplyInputRequired {
                        if let Some(raw) = &self.message_reply_input_raw {
                            raw.clone()
                        } else if self.message_reply_input.is_empty() {
                            vec![whalerein_proto::InputKind::InputApproval as i32]
                        } else {
                            self.message_reply_input
                                .iter()
                                .map(|kind| *kind as i32)
                                .collect()
                        }
                    } else {
                        Vec::new()
                    };
                let raw_state = self.message_reply_state_raw.unwrap_or(state as i32);
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::MessageReply(
                        whalerein_proto::MessageReply {
                            session_id: read.session_id,
                            submitted_message_id: read.submitted_message_id,
                            state: raw_state,
                            committed,
                            pending_input,
                        },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::OpenAttachment(open)) => return self.attachment_open(open),
            Some(Payload::ReadHistory(read)) => {
                use whalerein_proto::*;
                if self.history_offline_once {
                    self.history_offline_once = false;
                    self.history_offline_reply = true;
                    return Err(ErrorCode::Unavailable);
                }
                self.history_reads += 1;
                self.history_request_bytes.push(read.max_bytes);
                let session = Some(SessionKey {
                    host_id: "host-1".into(),
                    session_id: read.session_id.clone(),
                });
                let projection = self.history_projection.clone();
                if let Some(exact) = read.exact.clone() {
                    let message = self
                        .history_messages
                        .iter()
                        .find(|message| message.message_id == exact.message_id)
                        .cloned();
                    return match message {
                        Some(message) => Ok(ResponsePayload {
                            payload: Some(response_payload::Payload::HistoryPage(HistoryPage {
                                session,
                                batch: Some(HistoryBatch {
                                    from_cursor: format!("exact-before:{}", exact.message_id),
                                    to_cursor: self.history_cut.clone(),
                                    batch_id: format!("exact:{}", exact.message_id),
                                    changes: vec![MessageUpsert {
                                        message: Some(message),
                                        origin: None,
                                    }],
                                    projection_id: projection.clone(),
                                }),
                                cut_cursor: self.history_cut.clone(),
                                complete: true,
                                snapshot: false,
                                continuation: String::new(),
                                projection_id: projection,
                                source: self.history_source.unwrap_or(HistorySource::Online as i32),
                            })),
                            ..Default::default()
                        }),
                        None => return Err(ErrorCode::NotFound),
                    };
                }
                if let Some(page) = read.page.as_ref() {
                    let total = self.history_messages.len();
                    if page.before_cursor.is_empty() && !read.cut_cursor.is_empty() {
                        if let Some(gate) = self.history_reverse_gate.take() {
                            let _ = gate.entered.send(());
                            self.pending_history_gate = Some(gate.release);
                        }
                    }
                    if let Some(error) = self.history_reverse_error {
                        return Err(error);
                    }
                    let cut = if read.cut_cursor.is_empty() {
                        &self.history_cut
                    } else {
                        &read.cut_cursor
                    };
                    let fixed_end = if self.history_positions.is_empty() {
                        total
                    } else {
                        self.history_positions
                            .get(cut)
                            .copied()
                            .ok_or(ErrorCode::SnapshotRequired)?
                    };
                    let requested = if self.history_page_size > 0 {
                        self.history_page_size
                    } else {
                        read.max_messages.max(1) as usize
                    };
                    let before = page.before_cursor.as_str();
                    let end = if before.is_empty() {
                        fixed_end
                    } else {
                        let index = before
                            .strip_prefix("page:")
                            .and_then(|value| value.parse::<usize>().ok())
                            .ok_or(ErrorCode::InvalidArgument)?;
                        index.min(fixed_end)
                    };
                    let start = end.saturating_sub(requested);
                    let changes = if before.is_empty() && self.history_empty_first_page {
                        // The first source range contains no projectable entries.
                        Vec::new()
                    } else {
                        history_upserts(self.history_messages[start..end].to_vec())
                    };
                    let next = format!("page:{start}");
                    let complete = start == 0;
                    return Ok(ResponsePayload {
                        payload: Some(response_payload::Payload::HistoryPage(HistoryPage {
                            session,
                            batch: Some(HistoryBatch {
                                from_cursor: next.clone(),
                                to_cursor: if read.cut_cursor.is_empty() {
                                    format!("page:{end}")
                                } else {
                                    cut.clone()
                                },
                                batch_id: format!("page:{start}:{end}"),
                                changes,
                                projection_id: projection.clone(),
                            }),
                            cut_cursor: cut.clone(),
                            complete,
                            snapshot: false,
                            continuation: if complete { String::new() } else { next },
                            projection_id: projection,
                            source: self.history_source.unwrap_or(HistorySource::Online as i32),
                        })),
                        ..Default::default()
                    });
                }
                if let Some(error) = self.history_forward_error {
                    return Err(error);
                }
                if self.history_forward_wrong_payload {
                    return Ok(ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::Pong(
                            whalerein_proto::Pong {
                                host_time_unix_ms: 1,
                            },
                        )),
                        ..Default::default()
                    });
                }
                if !read.snapshot && !self.history_positions.is_empty() {
                    let cut = if read.cut_cursor.is_empty() {
                        &self.history_cut
                    } else {
                        &read.cut_cursor
                    };
                    let end = self
                        .history_positions
                        .get(cut)
                        .copied()
                        .ok_or(ErrorCode::SnapshotRequired)?;
                    let start = self
                        .history_positions
                        .get(&read.after_cursor)
                        .copied()
                        .ok_or(ErrorCode::SnapshotRequired)?;
                    if end < start {
                        return Err(ErrorCode::SnapshotRequired);
                    }
                    let capped = end.min(start + read.max_messages.max(1) as usize);
                    let next = if capped == end {
                        cut
                    } else {
                        self.history_positions
                            .iter()
                            .find(|(_, index)| **index == capped)
                            .map(|(position, _)| position)
                            .ok_or(ErrorCode::SnapshotRequired)?
                    };
                    return Ok(ResponsePayload {
                        payload: Some(response_payload::Payload::HistoryPage(HistoryPage {
                            session,
                            cut_cursor: cut.clone(),
                            complete: capped == end,
                            projection_id: projection.clone(),
                            source: self.history_source.unwrap_or(HistorySource::Online as i32),
                            batch: Some(HistoryBatch {
                                from_cursor: read.after_cursor.clone(),
                                to_cursor: next.clone(),
                                batch_id: format!("delta:{}:{next}", read.after_cursor),
                                projection_id: projection,
                                changes: history_upserts(
                                    self.history_messages[start..capped].to_vec(),
                                ),
                            }),
                            ..Default::default()
                        })),
                        ..Default::default()
                    });
                }
                let cut = self.history_cut.clone();
                let advance = if !read.snapshot && read.after_cursor == cut {
                    self.history_advance.take()
                } else {
                    None
                };
                let (from_cursor, to_cursor, changes) = match advance {
                    Some((messages, next)) => {
                        self.history_cut = next.clone();
                        (read.after_cursor.clone(), next, history_upserts(messages))
                    }
                    None if read.snapshot || read.after_cursor.is_empty() => (
                        "bookmark:initial".into(),
                        cut.clone(),
                        history_upserts(self.history_messages.clone()),
                    ),
                    None if read.after_cursor == cut => {
                        (read.after_cursor.clone(), cut.clone(), vec![])
                    }
                    None => (
                        read.after_cursor.clone(),
                        cut.clone(),
                        history_upserts(self.history_messages.clone()),
                    ),
                };
                ResponsePayload {
                    payload: Some(response_payload::Payload::HistoryPage(HistoryPage {
                        session,
                        batch: Some(HistoryBatch {
                            from_cursor,
                            to_cursor: to_cursor.clone(),
                            batch_id: format!("batch:{}:{to_cursor}", read.after_cursor),
                            changes,
                            projection_id: projection.clone(),
                        }),
                        cut_cursor: to_cursor,
                        complete: true,
                        snapshot: read.snapshot,
                        continuation: String::new(),
                        projection_id: projection,
                        source: self.history_source.unwrap_or(HistorySource::Online as i32),
                    })),
                    ..Default::default()
                }
            }
            Some(Payload::WatchSession(watch)) => {
                if let Some(code) = self.watch_start_error {
                    return Err(code);
                }
                let mut ready = fake_watch(
                    &watch.session_id,
                    &self.history_cut,
                    self.history_watch_projection
                        .as_deref()
                        .unwrap_or("projection-1"),
                    self.question_descriptor.clone(),
                );
                if let Some(run_phase) = self.watch_run_phase {
                    if let Some(state) = ready.state.as_mut() {
                        state.run_phase = run_phase;
                    }
                }
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::WatchReady(
                        ready,
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::CheckVersions(_)) => {
                if let Some(code) = self.version_check_error {
                    return Ok(ResponsePayload {
                        error_code: code as i32,
                        ..Default::default()
                    });
                }
                if self.wrong_version_check_payload {
                    return Ok(ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::Pong(
                            whalerein_proto::Pong {
                                host_time_unix_ms: 1,
                            },
                        )),
                        ..Default::default()
                    });
                }
                let checks = self.version_checks.clone().unwrap_or_else(|| {
                    vec![whalerein_proto::VersionCheck {
                        watch_id: "watch-1".into(),
                        revision: 1,
                        run_phase: whalerein_proto::RunPhase::Idle as i32,
                        live_epoch: "epoch".into(),
                        history_head: self.history_cut.clone(),
                        projection_id: self
                            .history_watch_projection
                            .clone()
                            .unwrap_or_else(|| "projection-1".into()),
                        questions: Some(self.question_descriptor.clone()),
                    }]
                });
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::VersionChecks(
                        whalerein_proto::VersionChecks { checks },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::UnwatchSession(_)) => ResponsePayload::default(),
            Some(Payload::WaitSession(wait)) => {
                self.wait_queries += 1;
                self.wait_last_timeout_ms = wait.timeout_ms;
                self.wait_ids.push(wait.wait_id.clone());
                self.wait_timeout_values.push(wait.timeout_ms);
                self.pending_wait_delay_ms = std::mem::take(&mut self.wait_receipt_delay_ms);
                if self.wait_foreign_frame_once {
                    self.wait_foreign_frame_once = false;
                    self.foreign_frame_error = true;
                    self.pending_source_error = Some(ErrorCode::Unauthorized);
                    return Ok(ResponsePayload {
                        error_code: ErrorCode::Unauthorized as i32,
                        error_detail: "source authorization failed".into(),
                        ..Default::default()
                    });
                }
                if self.wait_corrupt_source_error_once {
                    self.wait_corrupt_source_error_once = false;
                    self.corrupt_source_error = true;
                    self.pending_source_error = Some(ErrorCode::Unauthorized);
                    return Ok(ResponsePayload {
                        error_code: ErrorCode::Unauthorized as i32,
                        error_detail: "source authorization failed".into(),
                        ..Default::default()
                    });
                }
                if self.wait_conflicting_source_error_once {
                    self.wait_conflicting_source_error_once = false;
                    self.conflicting_source_error = true;
                    self.pending_source_error = Some(ErrorCode::Unauthorized);
                    return Ok(ResponsePayload {
                        error_code: ErrorCode::Unauthorized as i32,
                        error_detail: "source authorization failed".into(),
                        ..Default::default()
                    });
                }
                if self.wait_forged_success_once {
                    self.wait_forged_success_once = false;
                    self.forged_source_success = true;
                    self.pending_source_error = Some(ErrorCode::Unauthorized);
                    return Ok(ResponsePayload {
                        error_code: ErrorCode::Unauthorized as i32,
                        error_detail: "source authorization failed".into(),
                        ..Default::default()
                    });
                }
                if self.wait_replace_at == self.wait_queries {
                    self.channel = None;
                    self.fail_handshake_polls = self.fail_handshake_polls_after_replacement;
                    return Err(ErrorCode::ChannelReplaced);
                }
                if self.wait_unavailable_at == self.wait_queries {
                    return Err(ErrorCode::Unavailable);
                }
                if self.wait_source_unauthorized_once {
                    self.wait_source_unauthorized_once = false;
                    self.pending_source_error = Some(ErrorCode::Unauthorized);
                    return Ok(ResponsePayload {
                        error_code: ErrorCode::Unauthorized as i32,
                        error_detail: "source authorization failed".into(),
                        ..Default::default()
                    });
                }
                if self.wait_replaced_once {
                    self.wait_replaced_once = false;
                    self.channel = None;
                    return Err(ErrorCode::ChannelReplaced);
                }
                if self.wait_extra_replacements > 0 {
                    self.wait_extra_replacements -= 1;
                    self.channel = None;
                    return Err(ErrorCode::ChannelReplaced);
                }
                if self.wait_drop_channel_once {
                    self.wait_drop_channel_once = false;
                    self.channel = None;
                    return Err(ErrorCode::Unauthorized);
                }
                let reason = self.wait_reason.unwrap_or_else(|| {
                    let default = if self.wait_timeouts > 0 {
                        self.wait_timeouts -= 1;
                        whalerein_proto::WaitReason::WaitTimeout
                    } else {
                        whalerein_proto::WaitReason::WaitIdle
                    };
                    default as i32
                });
                ResponsePayload {
                    payload: Some(
                        whalerein_proto::response_payload::Payload::SessionWaitResult(
                            whalerein_proto::SessionWaitResult {
                                session_id: wait.session_id,
                                wait_id: if self.wait_bad_id {
                                    "other".into()
                                } else {
                                    wait.wait_id
                                },
                                reason,
                                state: (!self.wait_omit_state).then(|| {
                                    whalerein_proto::SessionWaitState {
                                        active: false,
                                        running: false,
                                        queue_available: false,
                                        pending_input: self.wait_pending_input.clone(),
                                    }
                                }),
                            },
                        ),
                    ),
                    ..Default::default()
                }
            }
            Some(Payload::CancelSessionWait(cancel)) => {
                self.wait_cancel_ids.push(cancel.wait_id);
                ResponsePayload::default()
            }
            Some(Payload::ReadWaitState(read)) => ResponsePayload {
                payload: Some(
                    whalerein_proto::response_payload::Payload::SessionWaitStateResult(
                        whalerein_proto::SessionWaitStateResult {
                            session_id: if self.wait_bad_id {
                                "other".into()
                            } else {
                                read.session_id
                            },
                            state: (!self.wait_omit_state).then(|| {
                                whalerein_proto::SessionWaitState {
                                    active: false,
                                    running: false,
                                    queue_available: false,
                                    pending_input: self.wait_pending_input.clone(),
                                }
                            }),
                        },
                    ),
                ),
                ..Default::default()
            },
            Some(Payload::GetCommandResult(get)) => {
                if self.get_command_result_wrong_payload {
                    return Ok(ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::Pong(
                            whalerein_proto::Pong {
                                host_time_unix_ms: 1,
                            },
                        )),
                        ..Default::default()
                    });
                }
                if self.pending_result_polls > 0 {
                    self.pending_result_polls -= 1;
                    ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::CommandResult(
                            CommandResult {
                                found: true,
                                status: OnlineStatus::HostAccepted as i32,
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    }
                } else {
                    let terminal = self
                        .command_results
                        .get(&get.command_id)
                        .cloned()
                        .unwrap_or_default();
                    ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::CommandResult(
                            CommandResult {
                                found: self.command_results.contains_key(&get.command_id),
                                status: self
                                    .settled_command_status_raw
                                    .unwrap_or(self.settled_command_status as i32),
                                result_payload: terminal.encode_to_vec(),
                                error_code: self.settled_error_code_raw.unwrap_or(
                                    self.settled_error_code.unwrap_or(ErrorCode::Unspecified)
                                        as i32,
                                ),
                            },
                        )),
                        ..Default::default()
                    }
                }
            }
            Some(Payload::GetHostCapabilities(_)) if self.legacy_capabilities_error.is_some() => {
                return Err(self.legacy_capabilities_error.unwrap());
            }
            Some(Payload::GetHostCapabilities(_)) => ResponsePayload {
                payload: Some(
                    whalerein_proto::response_payload::Payload::HostCapabilities(
                        whalerein_proto::HostCapabilities {
                            model_catalog: self.model_selection_available,
                            model_read: self.model_selection_available,
                            session_create: self.session_create_supported,
                            session_fork: self.session_fork_supported,
                            remote_fs_browse: true,
                            remote_fs_mkdir: true,
                            composer_commands: true,
                            file_attachments: true,
                        },
                    ),
                ),
                ..Default::default()
            },
            Some(Payload::ListModels(list)) => {
                if !self.model_selection_available {
                    return Err(ErrorCode::UnsupportedCapability);
                }
                self.last_list_models_instance = Some(list.agent_id.clone());
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::ModelCatalog(
                        whalerein_proto::ModelCatalog {
                            default_selection: Some(whalerein_proto::ModelChoice {
                                provider: "provider".into(),
                                model: "model".into(),
                                effort: None,
                            }),
                            effect_scope: "session_and_source_default_attempt".into(),
                            complete: true,
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::ReadSessionModel(_)) => {
                if !self.model_selection_available {
                    return Err(ErrorCode::UnsupportedCapability);
                }
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::SessionModel(
                        whalerein_proto::SessionModel {
                            next: self.model_observed.as_ref().map(|model| {
                                whalerein_proto::ModelChoice {
                                    provider: "provider".into(),
                                    model: model.clone(),
                                    effort: None,
                                }
                            }),
                            default_selection: Some(whalerein_proto::ModelChoice {
                                provider: "provider".into(),
                                model: "model".into(),
                                effort: None,
                            }),
                            default_is_fallback: true,
                            pending_known: true,
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::ListApprovals(list)) => {
                self.approval_queries.push(host_id.to_owned());
                self.approval_filters.push(list.session_id.clone());
                if let Some(code) = self.approval_list_error_once.take() {
                    return Ok(ResponsePayload {
                        error_code: code as i32,
                        error_detail: "transient approvals failure".into(),
                        ..Default::default()
                    });
                }
                if self.wrong_approvals_payload {
                    return Ok(ResponsePayload {
                        payload: Some(whalerein_proto::response_payload::Payload::Pong(
                            whalerein_proto::Pong {
                                host_time_unix_ms: 1,
                            },
                        )),
                        ..Default::default()
                    });
                }
                let rows = if host_id == "host-2" {
                    self.extra_host_approvals.clone()
                } else {
                    self.approvals.clone()
                };
                let ignored = self.approval_filter_ignored;
                ResponsePayload {
                    payload: Some(whalerein_proto::response_payload::Payload::ApprovalList(
                        whalerein_proto::ApprovalList {
                            approvals: rows
                                .into_iter()
                                .filter(|approval| {
                                    ignored
                                        || list.session_id.is_empty()
                                        || approval.session_id == list.session_id
                                })
                                .collect(),
                        },
                    )),
                    ..Default::default()
                }
            }
            Some(Payload::GetApproval(get)) => {
                self.approval_queries.push(host_id.to_owned());
                if let Some(code) = self.approval_error {
                    return Err(code);
                }
                let rows = if host_id == "host-2" {
                    &self.extra_host_approvals
                } else {
                    &self.approvals
                };
                match rows
                    .iter()
                    .find(|approval| approval.approval_id == get.approval_id)
                {
                    Some(approval) => {
                        let mut approval = approval.clone();
                        if let Some(id) = &self.approval_id_override {
                            approval.approval_id = id.clone();
                        }
                        ResponsePayload {
                            payload: Some(whalerein_proto::response_payload::Payload::Approval(
                                approval,
                            )),
                            ..Default::default()
                        }
                    }
                    None => return Err(ErrorCode::NotFound),
                }
            }
            Some(Payload::Ping(_)) => ResponsePayload {
                payload: Some(whalerein_proto::response_payload::Payload::Pong(
                    whalerein_proto::Pong {
                        host_time_unix_ms: 1,
                    },
                )),
                ..Default::default()
            },
            _ => {
                return Err(ErrorCode::UnsupportedCapability);
            }
        };
        Ok(response)
    }

    fn command(&mut self, request: &HostRequest) -> Result<(OnlineStatus, Vec<u8>), ErrorCode> {
        let channel = self.channel.clone().ok_or(ErrorCode::Conflict)?;
        let aad = crate::security::RequestAad {
            request_id: &request.request_id,
            host_id: &request.host_id,
            device_id: &request.device_id,
            kind: RequestKind::Command,
            command_id: &request.command_id,
            expires_at_unix_ms: request.expires_at_unix_ms,
        };
        let frame =
            crate::security::decode_frame(&request.body).map_err(|_| ErrorCode::InvalidArgument)?;
        let plaintext = channel
            .peer_view()
            .open_request(&aad, &frame)
            .map_err(|_| ErrorCode::InvalidArgument)?;
        let payload = whalerein_proto::RequestPayload::decode(plaintext.as_slice())
            .map_err(|_| ErrorCode::InvalidArgument)?;
        if let Some(whalerein_proto::request_payload::Payload::SendMessage(ref send)) =
            payload.payload
        {
            self.last_delivery_mode = Some(send.delivery_mode);
        }
        let seal_error =
            |code: ErrorCode, detail: &str| -> Result<(OnlineStatus, Vec<u8>), ErrorCode> {
                let payload = ResponsePayload {
                    error_code: code as i32,
                    error_detail: detail.to_owned(),
                    ..Default::default()
                };
                let sealed = channel
                    .peer_view()
                    .seal_request(&aad, &payload.encode_to_vec())
                    .map_err(|_| ErrorCode::Internal)?;
                Ok((OnlineStatus::Failed, sealed.encode_to_vec()))
            };
        let response = ResponsePayload {
            payload: Some(match payload.payload {
                Some(whalerein_proto::request_payload::Payload::CreateSession(create)) => {
                    if let Some(code) = self.legacy_capabilities_error {
                        return seal_error(code, "capability error");
                    }
                    if !create.agent_id.is_empty() && !self.sources.is_empty() {
                        let eligible = self.sources.iter().any(|s| {
                            s.agent_id == create.agent_id
                                && s.checked
                                && s.availability
                                    == whalerein_proto::SourceAvailability::SourceOnline as i32
                        });
                        if !eligible {
                            return seal_error(
                                ErrorCode::Unavailable,
                                &format!("instance {} unavailable", create.agent_id),
                            );
                        }
                    }
                    if !self.session_create_supported {
                        return seal_error(
                            ErrorCode::UnsupportedCapability,
                            "session create unsupported",
                        );
                    }
                    self.create_calls += 1;
                    self.last_create_input = Some(create);
                    let receipt =
                        self.lifecycle_receipt(&self.create_reply.clone(), "create", None);
                    whalerein_proto::response_payload::Payload::LifecycleReceipt(receipt)
                }
                Some(whalerein_proto::request_payload::Payload::ForkSession(fork)) => {
                    if let Some(code) = self.legacy_capabilities_error {
                        return seal_error(code, "capability error");
                    }
                    if !self.session_fork_supported {
                        return seal_error(
                            ErrorCode::UnsupportedCapability,
                            "session fork unsupported",
                        );
                    }
                    self.fork_calls += 1;
                    self.last_fork_parent = Some(fork.session_id.clone());
                    let receipt = self.lifecycle_receipt(
                        &self.fork_reply.clone(),
                        "fork",
                        Some(&fork.session_id),
                    );
                    if !receipt.session_id.is_empty() {
                        self.forked_children
                            .push((receipt.session_id.clone(), fork.session_id));
                    }
                    whalerein_proto::response_payload::Payload::LifecycleReceipt(receipt)
                }
                Some(whalerein_proto::request_payload::Payload::SelectSessionModel(selection)) => {
                    if !self.model_selection_available {
                        return seal_error(
                            ErrorCode::UnsupportedCapability,
                            "model selection unsupported",
                        );
                    }
                    self.last_select_model_instance = selection.instance_id.clone();
                    whalerein_proto::response_payload::Payload::ModelSelectionReceipt(
                        whalerein_proto::ModelSelectionReceipt {
                            selected: Some(whalerein_proto::ModelChoice {
                                provider: selection.provider,
                                model: selection.model,
                                effort: selection.effort,
                            }),
                            effect_scope: "session_and_source_default_attempt".into(),
                            default_persistence: "unconfirmed".into(),
                        },
                    )
                }
                Some(whalerein_proto::request_payload::Payload::AnswerQuestion(answer)) => {
                    let phase = if answer.expected_phase
                        == whalerein_proto::QuestionPhase::QuestionOpen as i32
                    {
                        whalerein_proto::QuestionPhase::QuestionSettled
                    } else {
                        whalerein_proto::QuestionPhase::QuestionReplyQueued
                    };
                    whalerein_proto::response_payload::Payload::QuestionReceipt(
                        whalerein_proto::QuestionReceipt {
                            batch_id: answer.batch_id,
                            phase: self.question_receipt_phase_override.unwrap_or(phase as i32),
                        },
                    )
                }
                Some(whalerein_proto::request_payload::Payload::ResolveApproval(resolve)) => {
                    if let Some(code) = self.list_sources_error.or(self.approval_error) {
                        return seal_error(code, "approval rejected");
                    }
                    let rows = if request.host_id == "host-2" {
                        &self.extra_host_approvals
                    } else {
                        &self.approvals
                    };
                    if let Some(current) = rows
                        .iter()
                        .find(|approval| approval.approval_id == resolve.approval_id)
                    {
                        if !self.sources.is_empty() && !current.instance_id.is_empty() {
                            let eligible = self.sources.iter().any(|s| {
                                s.agent_id == current.instance_id
                                    && s.checked
                                    && s.availability
                                        == whalerein_proto::SourceAvailability::SourceOnline as i32
                            });
                            if !eligible {
                                return seal_error(
                                    ErrorCode::Unavailable,
                                    &format!("instance {} unavailable", current.instance_id),
                                );
                            }
                        }
                        if current.version != resolve.expected_version {
                            return seal_error(
                                ErrorCode::ApprovalVersionMismatch,
                                "approval version mismatch",
                            );
                        }
                        if current.digest != resolve.expected_digest {
                            return seal_error(
                                ErrorCode::PayloadDigestMismatch,
                                "approval digest mismatch",
                            );
                        }
                    }
                    self.approval_resolutions.push((
                        request.host_id.clone(),
                        resolve.approval_id,
                        resolve.decision,
                    ));
                    whalerein_proto::response_payload::Payload::CommandAccepted(
                        whalerein_proto::CommandAccepted {
                            message_id: "message-1".into(),
                            delivery_id: "delivery-1".into(),
                        },
                    )
                }
                _ => whalerein_proto::response_payload::Payload::CommandAccepted(
                    whalerein_proto::CommandAccepted {
                        message_id: "message-1".into(),
                        delivery_id: "delivery-1".into(),
                    },
                ),
            }),
            ..Default::default()
        };
        self.command_results
            .insert(request.command_id.clone(), response.clone());
        let sealed = channel
            .peer_view()
            .seal_request(&aad, &response.encode_to_vec())
            .map_err(|_| ErrorCode::Internal)?;
        self.commands_seen += 1;
        if self.drop_channel_after_command {
            self.drop_channel();
        }
        if self.revoke_after_command {
            self.revoked = true;
        }
        let body = if std::mem::take(&mut self.omit_next_command_response_body) {
            Vec::new()
        } else {
            sealed.encode_to_vec()
        };
        Ok((OnlineStatus::HostAccepted, body))
    }
}

impl Default for FakeHost {
    fn default() -> Self {
        Self::new()
    }
}

fn error_response(status: u16, code: ErrorCode, message: &str) -> MockResponse {
    MockResponse::json(
        status,
        &ErrorResponse {
            code: code as i32,
            message: message.into(),
            ..Default::default()
        },
    )
}

/// An in-process WebSocket relay for the fake Access/Host pair.
///
/// The HTTP fixture cannot serve the epoch-6 query lane. This WebSocket server accepts
/// the device connection, acknowledges its subscriptions, routes each `query`
/// PUBLISH to the same `FakeHost` used by the HTTP fixture, and publishes the
/// correlated `HostResult` on the device reply topic with WebSocket Correlation
/// Data, Response Topic and Message Expiry semantics. Tests can also publish
/// control events, previews and notices into the subscribed device session.
pub struct FakeWs {
    url: String,
    shared: Arc<WsShared>,
}

struct WsShared {
    host: Arc<Mutex<FakeHost>>,
    admitting: tokio::sync::watch::Sender<bool>,
    /// Artificial delay before the WebSocket upgrade handler starts, so a test
    /// can make the transport readiness lag the authority fetch.
    handshake_delay_ms: AtomicU64,
    /// Holds every WebSocket upgrade until the test releases it, letting a test
    /// observe that the authority fetch is in flight while the transport is not
    /// yet ready without relying on wall-clock thresholds.
    handshake_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Upgrades currently waiting on the gate.
    pending_handshakes: AtomicUsize,
    state: Mutex<WsState>,
    ready: tokio::sync::Notify,
}

struct WsState {
    next_conn: u64,
    next_pkid: u16,
    connections: HashMap<u64, WsConn>,
}

struct WsConn {
    filters: Vec<String>,
    outgoing: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
}

impl FakeWs {
    pub async fn start(host: Arc<Mutex<FakeHost>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}{}",
            listener.local_addr().unwrap(),
            whalerein_endpoint::WS_PATH
        );
        let shared = Arc::new(WsShared {
            host,
            admitting: tokio::sync::watch::channel(true).0,
            handshake_delay_ms: AtomicU64::new(0),
            handshake_gate: Mutex::new(None),
            pending_handshakes: AtomicUsize::new(0),
            state: Mutex::new(WsState {
                next_conn: 1,
                next_pkid: 1,
                connections: HashMap::new(),
            }),
            ready: tokio::sync::Notify::new(),
        });
        let accept = shared.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let shared = accept.clone();
                tokio::spawn(async move {
                    let delay = shared
                        .handshake_delay_ms
                        .load(std::sync::atomic::Ordering::Acquire);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    shared
                        .pending_handshakes
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let gate = shared
                        .handshake_gate
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    if let Some(gate) = gate {
                        gate.notified().await;
                    }
                    shared
                        .pending_handshakes
                        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    serve_ws_connection(shared, stream).await;
                });
            }
        });
        Self { url, shared }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub fn set_admitting(&self, admitting: bool) {
        self.shared.admitting.send_replace(admitting);
    }

    /// Hold every subsequent WebSocket upgrade until the returned handle is
    /// notified, and report how many upgrades are currently waiting.
    ///
    /// A test can assert that the authority fetch is already in flight while
    /// the transport is provably not ready, without any wall-clock threshold.
    pub fn gate_handshakes(&self) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        *self
            .shared
            .handshake_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gate.clone());
        gate
    }

    /// Number of WebSocket upgrades waiting on the gate (or, without a gate,
    /// currently starting).
    pub fn pending_handshakes(&self) -> usize {
        self.shared
            .pending_handshakes
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Wait until one device session has connected.
    pub async fn wait_ready(&self) {
        loop {
            let ready = !self.shared.state.lock().unwrap().connections.is_empty();
            if ready {
                return;
            }
            self.shared.ready.notified().await;
        }
    }

    fn publish_to_subscribers(&self, channel: &str, reliable: bool, payload: Vec<u8>) {
        let mut senders = Vec::new();
        let mut ids = Vec::new();
        {
            let mut state = self.shared.state.lock().unwrap();
            let matching: Vec<_> = state
                .connections
                .values()
                .filter(|conn| {
                    conn.filters.is_empty() || conn.filters.iter().any(|filter| filter == channel)
                })
                .map(|conn| conn.outgoing.clone())
                .collect();
            for outgoing in matching {
                state.next_pkid = state.next_pkid.wrapping_add(1).max(1);
                senders.push(outgoing);
                ids.push(state.next_pkid);
            }
        }
        for (tx, id) in senders.into_iter().zip(ids) {
            let frame = ws_frame(
                crate::access::ws::FrameType::Deliver,
                if reliable {
                    crate::access::ws::FLAG_RELIABLE
                } else {
                    crate::access::ws::FLAG_BEST_EFFORT
                },
                channel,
                Vec::new(),
                payload.clone(),
                if reliable { u64::from(id) } else { 0 },
            );
            let _ = tx.send(frame);
        }
    }

    /// Publish one control-class event envelope to the device event channel.
    pub fn publish_event(&self, envelope: &whalerein_proto::EventEnvelope) {
        let channel = crate::access::device_event_channel(&envelope.host_id, &envelope.device_id);
        self.publish_to_subscribers(&channel, true, envelope.encode_to_vec());
    }

    /// Publish one live-class preview envelope to the device live channel.
    pub fn publish_live(&self, envelope: &whalerein_proto::EventEnvelope) {
        let channel = crate::access::device_live_channel(&envelope.host_id, &envelope.device_id);
        self.publish_to_subscribers(&channel, false, envelope.encode_to_vec());
    }

    /// Publish one packet-sized result notice to the device notice channel.
    pub fn publish_notice(&self, notice: &whalerein_proto::RequestStateNotice) {
        let channel = crate::access::device_notice_channel(&notice.host_id, &notice.device_id);
        self.publish_to_subscribers(&channel, true, notice.encode_to_vec());
    }
}

/// Encode one test frame with the production codec.
fn ws_frame(
    kind: crate::access::ws::FrameType,
    flags: u16,
    channel: &str,
    correlation: Vec<u8>,
    body: Vec<u8>,
    message_id: u64,
) -> Vec<u8> {
    crate::access::ws::Frame {
        kind: Some(kind),
        flags,
        message_id,
        channel: channel.to_owned(),
        correlation,
        body,
        ..Default::default()
    }
    .encode()
    .expect("fixture frame")
}

async fn serve_ws_connection(shared: Arc<WsShared>, stream: tokio::net::TcpStream) {
    use futures_util::SinkExt;
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    let socket = accept_ws_socket(stream).await;
    let (mut sink, mut incoming) = socket.split();
    let (outgoing, mut outgoing_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let writer = tokio::spawn(async move {
        while let Some(bytes) = outgoing_rx.recv().await {
            if sink.send(WsMessage::Binary(bytes.into())).await.is_err() {
                return;
            }
        }
    });

    let mut admitting = shared.admitting.subscribe();
    if admitting.wait_for(|ready| *ready).await.is_err() {
        writer.abort();
        return;
    }
    let id = {
        let mut state = shared.state.lock().unwrap();
        let id = state.next_conn;
        state.next_conn = state.next_conn.saturating_add(1);
        state.connections.insert(
            id,
            WsConn {
                filters: Vec::new(),
                outgoing: outgoing.clone(),
            },
        );
        id
    };
    shared.ready.notify_waiters();
    while let Some(message) = incoming.next().await {
        let Ok(WsMessage::Binary(bytes)) = message else {
            if matches!(message, Ok(WsMessage::Close(_)) | Err(_)) {
                break;
            }
            continue;
        };
        let Ok(frame) = crate::access::ws::Frame::decode(&bytes) else {
            break;
        };
        match frame.kind {
            Some(crate::access::ws::FrameType::Subscribe) => {
                let mut state = shared.state.lock().unwrap();
                if let Some(conn) = state.connections.get_mut(&id) {
                    conn.filters.push(frame.channel.clone());
                }
                shared.ready.notify_waiters();
            }
            Some(crate::access::ws::FrameType::Publish) => {
                let quota_reply = [
                    ("/command", "/receipt"),
                    ("/read", "/state"),
                    ("/heartbeat", "/heartbeat-ack"),
                ]
                .into_iter()
                .find_map(|(from, to)| {
                    frame
                        .channel
                        .strip_suffix(from)
                        .map(|prefix| format!("{prefix}{to}"))
                });
                let quota_hint = shared.host.lock().unwrap().quota_block_retry_after_ms;
                if let (Some(reply_channel), Some(retry_after_ms)) = (quota_reply, quota_hint) {
                    shared.host.lock().unwrap().quota_blocked_frames += 1;
                    let message_id = {
                        let mut inner = shared.state.lock().unwrap();
                        inner.next_pkid = inner.next_pkid.wrapping_add(1).max(1);
                        inner.next_pkid
                    };
                    let bytes = crate::access::ws::Frame {
                        kind: Some(crate::access::ws::FrameType::Deliver),
                        flags: crate::access::ws::FLAG_RELIABLE,
                        message_id: u64::from(message_id),
                        error_code: 503,
                        reason: whalerein_proto::ErrorCode::QuotaExhausted as u32,
                        retry_after_ms,
                        channel: reply_channel,
                        correlation: frame.correlation.clone(),
                        ..Default::default()
                    }
                    .encode()
                    .expect("quota status frame");
                    let _ = outgoing.send(bytes);
                    continue;
                }
                if frame.channel.ends_with("/read") {
                    let Ok(request_id) = String::from_utf8(frame.correlation.clone()) else {
                        continue;
                    };
                    let state = shared
                        .host
                        .lock()
                        .unwrap()
                        .requests
                        .get(&request_id)
                        .cloned();
                    if let Some(state) = state {
                        let reply_channel =
                            crate::access::device_state_channel(&state.host_id, &state.device_id);
                        let message_id = {
                            let mut inner = shared.state.lock().unwrap();
                            inner.next_pkid = inner.next_pkid.wrapping_add(1).max(1);
                            inner.next_pkid
                        };
                        let bytes = ws_frame(
                            crate::access::ws::FrameType::Deliver,
                            crate::access::ws::FLAG_RELIABLE,
                            &reply_channel,
                            request_id.into_bytes(),
                            state.encode_to_vec(),
                            u64::from(message_id),
                        );
                        let _ = outgoing.send(bytes);
                    }
                    continue;
                }
                if frame.channel.ends_with("/heartbeat") {
                    let reply_channel = match frame.channel.rsplit_once("/device/") {
                        Some((prefix, rest)) => {
                            let device = rest.trim_end_matches("/heartbeat");
                            format!("{prefix}/device/{device}/heartbeat-ack")
                        }
                        None => continue,
                    };
                    let message_id = {
                        let mut inner = shared.state.lock().unwrap();
                        inner.next_pkid = inner.next_pkid.wrapping_add(1).max(1);
                        inner.next_pkid
                    };
                    let bytes = ws_frame(
                        crate::access::ws::FrameType::Deliver,
                        crate::access::ws::FLAG_RELIABLE,
                        &reply_channel,
                        frame.correlation.clone(),
                        Vec::new(),
                        u64::from(message_id),
                    );
                    let _ = outgoing.send(bytes);
                    continue;
                }
                if frame.channel.ends_with("/command") {
                    let Ok(request) = HostRequest::decode(frame.body.as_slice()) else {
                        continue;
                    };
                    let (duplicate, rejection_command_id) = {
                        let mut host = shared.host.lock().unwrap();
                        let duplicate = host.reject_duplicate_command_receipts
                            && host.requests.values().any(|state| {
                                state.command_id == request.command_id
                                    && state.request_id != request.request_id
                            });
                        if duplicate {
                            host.duplicate_command_rejections += 1;
                        }
                        (
                            duplicate,
                            host.duplicate_rejection_command_id_override.clone(),
                        )
                    };
                    if duplicate {
                        // Mirror Access's strict receipt identity: the new
                        // request identity is rejected with a receipt that
                        // still names the durable command, and the Host never
                        // receives a second execution.
                        let receipt = RequestReceipt {
                            request_id: request.request_id.clone(),
                            status: OnlineStatus::Rejected as i32,
                            command_id: rejection_command_id
                                .unwrap_or_else(|| request.command_id.clone()),
                            expires_at_unix_ms: request.expires_at_unix_ms,
                            error_code: 0,
                        };
                        let reply_channel = crate::access::device_receipt_channel(
                            &request.host_id,
                            &request.device_id,
                        );
                        let message_id = {
                            let mut inner = shared.state.lock().unwrap();
                            inner.next_pkid = inner.next_pkid.wrapping_add(1).max(1);
                            inner.next_pkid
                        };
                        let bytes = ws_frame(
                            crate::access::ws::FrameType::Deliver,
                            crate::access::ws::FLAG_RELIABLE,
                            &reply_channel,
                            request.request_id.clone().into_bytes(),
                            receipt.encode_to_vec(),
                            u64::from(message_id),
                        );
                        let _ = outgoing.send(bytes);
                        continue;
                    }
                    let (receipt, state) = {
                        let mut host = shared.host.lock().unwrap();
                        if !host.host_online {
                            let state = RequestState {
                                request_id: request.request_id.clone(),
                                host_id: request.host_id.clone(),
                                device_id: request.device_id.clone(),
                                status: OnlineStatus::HostOffline as i32,
                                command_id: request.command_id.clone(),
                                payload_digest: request.payload_digest.clone(),
                                expires_at_unix_ms: request.expires_at_unix_ms,
                                ..Default::default()
                            };
                            host.requests
                                .insert(request.request_id.clone(), state.clone());
                            let receipt = RequestReceipt {
                                request_id: request.request_id.clone(),
                                status: OnlineStatus::HostOffline as i32,
                                command_id: request.command_id.clone(),
                                expires_at_unix_ms: request.expires_at_unix_ms,
                                error_code: 0,
                            };
                            (receipt, state)
                        } else {
                            let (status, body) = match host.command(&request) {
                                Ok((status, body)) => (status, body),
                                Err(_) => (OnlineStatus::Rejected, Vec::new()),
                            };
                            let state = RequestState {
                                request_id: request.request_id.clone(),
                                host_id: request.host_id.clone(),
                                device_id: request.device_id.clone(),
                                status: status as i32,
                                command_id: request.command_id.clone(),
                                payload_digest: request.payload_digest.clone(),
                                expires_at_unix_ms: request.expires_at_unix_ms,
                                result_body: body,
                                ..Default::default()
                            };
                            host.requests
                                .insert(request.request_id.clone(), state.clone());
                            let receipt = RequestReceipt {
                                request_id: request.request_id.clone(),
                                status: status as i32,
                                command_id: request.command_id.clone(),
                                expires_at_unix_ms: request.expires_at_unix_ms,
                                error_code: 0,
                            };
                            (receipt, state)
                        }
                    };
                    let _ = state;
                    if shared.host.lock().unwrap().drop_command_receipts {
                        continue;
                    }
                    let reply_channel =
                        crate::access::device_receipt_channel(&request.host_id, &request.device_id);
                    let message_id = {
                        let mut inner = shared.state.lock().unwrap();
                        inner.next_pkid = inner.next_pkid.wrapping_add(1).max(1);
                        inner.next_pkid
                    };
                    let bytes = ws_frame(
                        crate::access::ws::FrameType::Deliver,
                        crate::access::ws::FLAG_RELIABLE,
                        &reply_channel,
                        request.request_id.clone().into_bytes(),
                        receipt.encode_to_vec(),
                        u64::from(message_id),
                    );
                    let _ = outgoing.send(bytes);
                    continue;
                }
                if !frame.channel.ends_with("/query") {
                    continue;
                }
                let Ok(request) = HostRequest::decode(frame.body.as_slice()) else {
                    continue;
                };
                let (result, delay_ms, history_gate, close_after_reply) = {
                    let mut host = shared.host.lock().unwrap();
                    let (result, delay_ms) = ws_answer(&mut host, &request);
                    let close_after_reply = request.kind == RequestKind::Handshake as i32
                        && std::mem::take(&mut host.close_ws_after_next_handshake);
                    (
                        result,
                        delay_ms,
                        host.pending_history_gate.take(),
                        close_after_reply,
                    )
                };
                if delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
                let reply_channel =
                    crate::access::device_reply_channel(&request.host_id, &request.device_id);
                let deadline = frame.deadline_unix_ms;
                let reply_state = shared.clone();
                let reply_sender = outgoing.clone();
                let send_reply = move || {
                    let message_id = {
                        let mut state = reply_state.state.lock().unwrap();
                        state.next_pkid = state.next_pkid.wrapping_add(1).max(1);
                        state.next_pkid
                    };
                    let bytes = ws_frame(
                        crate::access::ws::FrameType::Deliver,
                        crate::access::ws::FLAG_RELIABLE,
                        &reply_channel,
                        request.request_id.as_bytes().to_vec(),
                        result.encode_to_vec(),
                        u64::from(message_id),
                    );
                    let _ = reply_sender.send(bytes);
                    let _ = deadline;
                };
                if let Some(gate) = history_gate {
                    tokio::spawn(async move {
                        if gate.await.is_ok() {
                            send_reply();
                        }
                    });
                } else {
                    send_reply();
                    if close_after_reply {
                        drop(send_reply);
                        shared.state.lock().unwrap().connections.remove(&id);
                        drop(outgoing);
                        let _ = writer.await;
                        return;
                    }
                }
            }
            _ => {}
        }
    }
    shared.state.lock().unwrap().connections.remove(&id);
    writer.abort();
}

/// A server-side WebSocket peer that answers the device query lane.
///
/// The peer decodes every inbound frame. A query publication is answered with
/// a rejected result so a caller observes a definite, bounded outcome instead
/// of waiting for a reply the fixture never sends. Every other frame is
/// forwarded to the test.
pub struct TestWsPeer {
    out: tokio::sync::mpsc::UnboundedSender<tokio_tungstenite::tungstenite::Message>,
    frames: tokio::sync::mpsc::UnboundedReceiver<crate::access::ws::Frame>,
    _reader: tokio::task::JoinHandle<()>,
}

impl Drop for TestWsPeer {
    fn drop(&mut self) {
        // Closing the peer closes the socket: the outbound sender is dropped
        // with the struct, and the reader must stop holding the read half.
        self._reader.abort();
    }
}

/// Accept the WebSocket handshake and start the query responder.
pub async fn accept_ws_peer(stream: tokio::net::TcpStream) -> TestWsPeer {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let socket = accept_ws_socket(stream).await;
    let (mut sink, mut stream) = socket.split();
    let (out, mut out_rx) = tokio::sync::mpsc::unbounded_channel::<WsMessage>();
    let (frames_tx, frames) = tokio::sync::mpsc::unbounded_channel();
    let outbound = out.clone();
    tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            if sink.send(message).await.is_err() {
                return;
            }
        }
    });
    let reader = tokio::spawn(async move {
        while let Some(message) = stream.next().await {
            match message {
                Ok(WsMessage::Binary(bytes)) => {
                    let Ok(frame) = crate::access::ws::Frame::decode(&bytes) else {
                        break;
                    };
                    if matches!(frame.kind, Some(crate::access::ws::FrameType::Publish))
                        && frame.channel.ends_with("/query")
                    {
                        let reply_channel =
                            frame.channel.trim_end_matches("/query").to_owned() + "/reply";
                        let result = whalerein_proto::HostResult {
                            request_id: String::from_utf8_lossy(&frame.correlation).into_owned(),
                            status: whalerein_proto::OnlineStatus::Rejected as i32,
                            error_code: whalerein_proto::ErrorCode::Unavailable as i32,
                            relay_version: crate::access::transport::RELAY_EPOCH_V6,
                            ..Default::default()
                        };
                        let reply = crate::access::ws::Frame {
                            kind: Some(crate::access::ws::FrameType::Deliver),
                            flags: crate::access::ws::FLAG_RELIABLE,
                            message_id: 1,
                            channel: reply_channel,
                            correlation: frame.correlation.clone(),
                            body: result.encode_to_vec(),
                            ..Default::default()
                        };
                        let Ok(bytes) = reply.encode() else { break };
                        if outbound.send(WsMessage::Binary(bytes.into())).is_err() {
                            break;
                        }
                    } else if frames_tx.send(frame).is_err() {
                        break;
                    }
                }
                Ok(WsMessage::Ping(payload)) => {
                    if outbound.send(WsMessage::Pong(payload)).is_err() {
                        break;
                    }
                }
                Ok(WsMessage::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    TestWsPeer {
        out,
        frames,
        _reader: reader,
    }
}

async fn accept_ws_socket(
    stream: tokio::net::TcpStream,
) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    #[allow(clippy::result_large_err)]
    let callback = |_request: &Request, mut response: Response| {
        response.headers_mut().insert(
            "sec-websocket-protocol",
            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                crate::access::ws::WS_SUBPROTOCOL,
            ),
        );
        Ok::<Response, ErrorResponse>(response)
    };
    tokio_tungstenite::accept_hdr_async(stream, callback)
        .await
        .expect("websocket handshake")
}

/// Read one forwarded frame.
pub async fn next_frame(peer: &mut TestWsPeer) -> crate::access::ws::Frame {
    peer.frames.recv().await.expect("websocket peer closed")
}

/// Read one forwarded frame, or `None` once the client closed.
pub async fn next_frame_or_closed(peer: &mut TestWsPeer) -> Option<crate::access::ws::Frame> {
    peer.frames.recv().await
}

/// Complete the device handshake. Access auto-subscribes all fixed device
/// channels during the `?host_id=<id>` HTTP upgrade, so the client sends zero
/// post-upgrade handshake frames.
pub async fn complete_device_handshake(_peer: &mut TestWsPeer) {}

/// Send one delivery for a channel.
pub async fn deliver(
    peer: &mut TestWsPeer,
    channel: &str,
    correlation: Vec<u8>,
    body: Vec<u8>,
    reliable: bool,
    message_id: u64,
) {
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    let frame = crate::access::ws::Frame {
        kind: Some(crate::access::ws::FrameType::Deliver),
        flags: if reliable {
            crate::access::ws::FLAG_RELIABLE
        } else {
            crate::access::ws::FLAG_BEST_EFFORT
        },
        message_id,
        channel: channel.to_owned(),
        correlation,
        body,
        ..Default::default()
    };
    peer.out
        .send(WsMessage::Binary(frame.encode().expect("frame").into()))
        .expect("deliver");
}

/// Close the peer with a library close code.
pub async fn close_peer(peer: &mut TestWsPeer, code: u16) {
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    peer.out
        .send(WsMessage::Close(Some(CloseFrame {
            code: CloseCode::Library(code),
            reason: "fixture".into(),
        })))
        .expect("close");
}

/// Answer one query-lane request through the same dispatch surface the HTTP
/// fixture uses, then translate the recorded outcome into a `HostResult`.
fn ws_answer(host: &mut FakeHost, request: &HostRequest) -> (whalerein_proto::HostResult, u64) {
    // The fake Host models one Host availability for both HTTP and the relay
    // lane. An offline Host rejects the query lane before dispatch so a client
    // reports host_offline instead of waiting for an uncertain command.
    if !host.host_online {
        let code = if host.pure_host_offline_reply {
            ErrorCode::Unspecified
        } else {
            ErrorCode::Unavailable
        };
        let mut result = ws_error_result(request, code);
        result.status = OnlineStatus::HostOffline as i32;
        return (result, 0);
    }
    let body = match serde_json::to_vec(request) {
        Ok(body) => body,
        Err(_) => return (ws_error_result(request, ErrorCode::InvalidArgument), 0),
    };
    let response = host.host_request(&request.host_id, &body);
    let delay_ms = response.delay_ms;
    let history_offline = std::mem::take(&mut host.history_offline_reply);
    let outcome = if history_offline {
        Some((
            OnlineStatus::HostOffline as i32,
            Vec::new(),
            0,
            request.command_id.clone(),
            request.channel_id.clone(),
            request.payload_digest.clone(),
        ))
    } else if response.status == 200 {
        host.requests.get(&request.request_id).map(|state| {
            (
                state.status,
                state.result_body.clone(),
                state.error_code,
                state.command_id.clone(),
                state.channel_id.clone(),
                state.payload_digest.clone(),
            )
        })
    } else {
        let error = serde_json::from_slice::<ErrorResponse>(&response.body).ok();
        Some((
            OnlineStatus::Rejected as i32,
            Vec::new(),
            error.as_ref().map_or(0, |error| error.code),
            request.command_id.clone(),
            request.channel_id.clone(),
            request.payload_digest.clone(),
        ))
    };
    let Some((status, result_body, error_code, command_id, channel_id, payload_digest)) = outcome
    else {
        return (ws_error_result(request, ErrorCode::Internal), delay_ms);
    };
    (
        whalerein_proto::HostResult {
            request_id: request.request_id.clone(),
            host_id: request.host_id.clone(),
            device_id: request.device_id.clone(),
            status,
            command_id,
            payload_digest,
            result_body,
            error_code,
            trace_id: request.trace_id.clone(),
            error_message: String::new(),
            completed_at_unix_ms: crate::util::now_unix_ms(),
            protocol_version: PROTOCOL_VERSION,
            channel_id,
            relay_version: crate::access::transport::RELAY_EPOCH_V6,
            result_reference: None,
        },
        delay_ms,
    )
}

fn ws_error_result(request: &HostRequest, code: ErrorCode) -> whalerein_proto::HostResult {
    whalerein_proto::HostResult {
        request_id: request.request_id.clone(),
        host_id: request.host_id.clone(),
        device_id: request.device_id.clone(),
        status: OnlineStatus::Rejected as i32,
        command_id: request.command_id.clone(),
        payload_digest: request.payload_digest.clone(),
        error_code: code as i32,
        trace_id: request.trace_id.clone(),
        channel_id: request.channel_id.clone(),
        relay_version: crate::access::transport::RELAY_EPOCH_V6,
        ..Default::default()
    }
}

/// A fake Access + fake host pair wired into one HTTP server.
pub struct FakeAccess {
    pub host: Arc<Mutex<FakeHost>>,
    pub server: MockServer,
    pub ws: FakeWs,
}

impl FakeAccess {
    pub async fn start() -> Self {
        let host = Arc::new(Mutex::new(FakeHost::new()));
        let ws = FakeWs::start(host.clone()).await;
        let handler_host = host.clone();
        let server = MockServer::start(Arc::new(move |request| {
            let mut host = handler_host.lock().expect("fake host");
            if host.fail_handshake_polls
                && request.method == "GET"
                && request.path.starts_with("/v1/requests/")
                && host
                    .handshake_request_ids
                    .contains(request.path.trim_start_matches("/v1/requests/"))
            {
                return MockResponse::empty(0);
            }
            let hello = request.method == "POST"
                && request.path == "/v1/pairing/claims"
                && serde_json::from_slice::<PairingClaimRequest>(&request.body)
                    .is_ok_and(|claim| claim.phase == PairingPhase::Hello as i32);
            if hello {
                if let Some((code, status)) = host.hello_terminal_response.take() {
                    return error_response(status, code, "synthetic response");
                }
            }
            let finish = request.method == "POST"
                && request.path == "/v1/pairing/claims"
                && serde_json::from_slice::<PairingClaimRequest>(&request.body)
                    .is_ok_and(|claim| claim.phase == PairingPhase::Finish as i32);
            if finish {
                if let Some(status) = host.unconfirmed_pair_finish_status.take() {
                    return error_response(
                        status,
                        ErrorCode::PairingCommittedUnconfirmed,
                        "committed pairing Host confirmation unknown",
                    );
                }
                if let Some(status) = host.committed_pair_finish_status.take() {
                    return error_response(
                        status,
                        ErrorCode::PairingCommittedUnavailable,
                        "committed pairing unavailable",
                    );
                }
            }
            if finish && host.fence_pair_finish_once {
                host.fence_pair_finish_once = false;
                return error_response(
                    host.fence_pair_finish_status,
                    ErrorCode::PairingFenced,
                    "pairing fenced by revocation",
                );
            }
            if finish {
                if let Some((saved_request, saved_response)) = &host.saved_pair_finish {
                    if saved_request == &request.body {
                        if host.drop_pair_finish_once {
                            return MockResponse::empty(0);
                        }
                        return MockResponse {
                            status: 200,
                            body: saved_response.clone(),
                            delay_ms: 0,
                        };
                    }
                }
            }
            let finish_body = if finish {
                Some(request.body.clone())
            } else {
                None
            };
            let revoke = request.method == "DELETE" && request.path.starts_with("/v1/devices/");
            if revoke && host.fail_revoke_before {
                return MockResponse::empty(0);
            }
            let drop_revoke_receipt = revoke && host.drop_revoke_receipt;
            let drop_receipt = host.drop_command_receipts
                && request.method == "POST"
                && request.path.ends_with("/requests")
                && serde_json::from_slice::<HostRequest>(&request.body)
                    .is_ok_and(|request| request.kind == RequestKind::Command as i32);
            let drop_query = host.drop_query_responses
                && request.method == "POST"
                && request.path.ends_with("/requests")
                && serde_json::from_slice::<HostRequest>(&request.body)
                    .is_ok_and(|request| request.kind == RequestKind::Query as i32);
            let mut response = host.handle(request);
            if hello {
                host.pair_hello_calls += 1;
                response.delay_ms = host.pair_hello_delay_ms;
            }
            if host.drop_pair_finish_once && finish && response.status == 200 {
                host.saved_pair_finish = Some((finish_body.unwrap(), response.body));
                return MockResponse::empty(0);
            }
            if drop_receipt || drop_revoke_receipt || drop_query {
                MockResponse::empty(0)
            } else {
                response
            }
        }))
        .await;
        Self { host, server, ws }
    }

    pub fn url(&self) -> url::Url {
        self.server.url()
    }

    /// The in-process WebSocket relay URL backing this fixture.
    pub fn ws_url(&self) -> String {
        self.ws.url()
    }

    pub fn pairing_uri(&self) -> String {
        let host = self.host.lock().unwrap();
        format!(
            "whalerein://pair?v=1&access={}&host={}&token={}&ws={}",
            url::form_urlencoded::byte_serialize(self.url().as_str().as_bytes())
                .collect::<String>(),
            host.host_id,
            host.token,
            url::form_urlencoded::byte_serialize(self.ws.url().as_bytes()).collect::<String>()
        )
    }

    /// The fingerprint the pairing prompt shows for this Host.
    pub fn fingerprint(&self) -> String {
        crate::security::fingerprint(self.host.lock().unwrap().identity.public_key())
            .expect("fixture Host key")
    }

    pub fn revoke(&self) {
        self.host.lock().unwrap().revoked = true;
    }

    pub fn fail_hosts(&self, fail: bool) {
        self.host.lock().unwrap().fail_hosts = fail;
    }
}

fn fake_question_stamp() -> whalerein_proto::QuestionStamp {
    whalerein_proto::QuestionStamp {
        observation_epoch: "question-epoch-1".into(),
        revision: 1,
    }
}

fn fake_question_descriptor() -> whalerein_proto::QuestionDescriptor {
    whalerein_proto::QuestionDescriptor {
        availability: whalerein_proto::QuestionAvailability::Available as i32,
        unavailable_code: String::new(),
        stamp: Some(fake_question_stamp()),
    }
}

fn fake_watch(
    session: &str,
    history_head: &str,
    projection: &str,
    question_descriptor: whalerein_proto::QuestionDescriptor,
) -> whalerein_proto::WatchReady {
    whalerein_proto::WatchReady {
        watch_id: "watch-1".into(),
        lease_ms: 30000,
        questions: Some(question_descriptor.clone()),
        state: Some(whalerein_proto::SessionState {
            session: Some(whalerein_proto::SessionKey {
                host_id: "host-1".into(),
                session_id: session.into(),
            }),
            live_epoch: "epoch".into(),
            revision: 1,
            history_head: history_head.into(),
            run_phase: whalerein_proto::RunPhase::Idle as i32,
            questions: Some(question_descriptor),
            projection_id: projection.into(),
        }),
    }
}

fn fake_session_summary(session_id: &str) -> SessionSummary {
    SessionSummary {
        session_id: session_id.into(),
        title: "test session".into(),
        cwd: "/work".into(),
        running: true,
        agent_available: true,
        instance_id: "test-agent".into(),
        source_capabilities: Some(whalerein_proto::SourceCapabilities {
            model_selection: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn history_message(message_id: &str, text: &str) -> whalerein_proto::ConversationMessage {
    whalerein_proto::ConversationMessage {
        message_id: message_id.into(),
        role: whalerein_proto::MessageRole::Assistant as i32,
        blocks: vec![whalerein_proto::ContentBlock {
            block_id: "text".into(),
            content: Some(whalerein_proto::content_block::Content::Text(
                whalerein_proto::TextContent { text: text.into() },
            )),
        }],
        ..Default::default()
    }
}

fn history_upserts(
    messages: Vec<whalerein_proto::ConversationMessage>,
) -> Vec<whalerein_proto::MessageUpsert> {
    messages
        .into_iter()
        .map(|message| whalerein_proto::MessageUpsert {
            message: Some(message),
            origin: None,
        })
        .collect()
}

// CLI assertions inspect the same redacted diagnostic record as Core.
pub use crate::diagnostics::journal::load_failure;

pub fn fake_unknown_status() -> OnlineStatus {
    OnlineStatus::Unknown
}
pub fn fake_succeeded_status() -> OnlineStatus {
    OnlineStatus::Succeeded
}

fn fake_question(
    session_id: &str,
    phase: whalerein_proto::QuestionPhase,
) -> whalerein_proto::QuestionBatch {
    whalerein_proto::QuestionBatch {
        session_id: session_id.into(),
        batch_id: "batch-1".into(),
        source_epoch: "epoch".into(),
        version: 1,
        digest: vec![7; 32],
        phase: phase as i32,
        questions: vec![whalerein_proto::QuestionItem {
            id: "q".into(),
            question: "Synthetic question".into(),
            options: vec![whalerein_proto::QuestionOption {
                label: "A".into(),
                description: Some("Option".into()),
            }],
            ..Default::default()
        }],
        answerable: matches!(
            phase,
            whalerein_proto::QuestionPhase::QuestionOpen
                | whalerein_proto::QuestionPhase::QuestionContinued
        ),
        content_unavailable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_crypto::{EphemeralSeed, Initiator};

    fn handshake_request(request_id: &str, channel_id: &str, body: Vec<u8>) -> HostRequest {
        HostRequest {
            request_id: request_id.into(),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            kind: RequestKind::Handshake as i32,
            channel_id: channel_id.into(),
            body,
            expires_at_unix_ms: 1,
            ..Default::default()
        }
    }

    fn begin_handshake(channel_id: &str) -> (Initiator, Vec<u8>) {
        begin_handshake_with_authority(channel_id, Vec::new())
    }

    fn begin_handshake_with_authority(
        channel_id: &str,
        scoped_authority: Vec<u8>,
    ) -> (Initiator, Vec<u8>) {
        let hello = ChannelHello {
            device_id: "device-1".into(),
            host_id: "host-1".into(),
            protocol_version: PROTOCOL_VERSION,
            capabilities: Some(default_capabilities()),
            client_nonce: "device-channel-nonce".into(),
            grant_id: "grant-1".into(),
            routing_version: 0,
            scoped_authority,
            ..Default::default()
        };
        Initiator::start(
            &channel_prologue("host-1", "device-1", channel_id),
            &hello.encode_to_vec(),
            &EphemeralSeed::generate().expect("ephemeral seed"),
        )
        .expect("handshake start")
    }

    fn complete_handshake(
        host: &FakeHost,
        device: &StaticIdentity,
        initiator: Initiator,
        ready: &[u8],
    ) -> Vec<u8> {
        complete_handshake_with_proof(host, device, initiator, ready, None)
    }

    /// Complete the handshake, optionally carrying a signed `ChannelFinish`.
    ///
    /// `session_proof` is a fixture proof key (PKCS#8) plus the App-session id;
    /// the fixture signs the canonical Host contract over the pre-finish
    /// transcript hash, exactly like Core does in production.
    fn complete_handshake_with_proof(
        host: &FakeHost,
        device: &StaticIdentity,
        initiator: Initiator,
        ready: &[u8],
        session_proof: Option<(&str, &[u8])>,
    ) -> Vec<u8> {
        let authenticated = initiator.receive(ready).expect("authenticate responder");
        let pin = host.identity.signing().public_key().fingerprint();
        let pre_finish = authenticated.pre_finish_transcript_hash();
        let payload = match session_proof {
            None => Vec::new(),
            Some((session_id, proof_key)) => {
                // Model the Cloud-signed window the real device receives: the
                // proof signs the authority window, not a fixed fixture epoch.
                let issued = crate::util::now_unix_ms();
                let expires = issued + 60_000;
                let input = crate::access::http::session_proof_input(
                    session_id,
                    "host-1",
                    "device-1",
                    "chan-a",
                    &pre_finish,
                    issued,
                    expires,
                );
                let pair = ring::signature::Ed25519KeyPair::from_pkcs8(proof_key)
                    .expect("fixture proof key");
                whalerein_proto::ChannelFinish {
                    session_proof: whalerein_proto::SessionProof {
                        session_id: session_id.into(),
                        host_id: "host-1".into(),
                        device_id: "device-1".into(),
                        channel_id: "chan-a".into(),
                        transcript_hash: pre_finish.to_vec(),
                        issued_at_unix_ms: issued,
                        expires_at_unix_ms: expires,
                        signature: pair.sign(input.as_bytes()).as_ref().to_vec(),
                    }
                    .encode_to_vec(),
                }
                .encode_to_vec()
            }
        };
        let (_session, msg3) = authenticated
            .finish(&pin, device.signing(), &payload)
            .expect("finish handshake");
        msg3
    }

    fn staged_authority(session_proof_public_key: Vec<u8>) -> Vec<u8> {
        let now = crate::util::now_unix_ms();
        whalerein_proto::ScopedAuthority {
            auth_version: "whalerein/v1/scoped-authority-v2".into(),
            authority_id: "authority-fixture".into(),
            issuer: "https://account.fixture.test".into(),
            audience: "https://access.fixture.test".into(),
            environment: "fixture".into(),
            workspace_id: "workspace".into(),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            session_id: "session-1".into(),
            session_proof_public_key,
            policy_revision: "policy".into(),
            issued_at_unix_ms: now,
            expires_at_unix_ms: now + 60_000,
            key_id: "key".into(),
            signature: vec![7; 64],
        }
        .encode_to_vec()
    }

    fn finish_with_proof(
        device: &StaticIdentity,
        authenticated: whalerein_crypto::AuthenticatedResponder,
        pin: &str,
        session_proof: whalerein_proto::SessionProof,
    ) -> Vec<u8> {
        let payload = whalerein_proto::ChannelFinish {
            session_proof: session_proof.encode_to_vec(),
        }
        .encode_to_vec();
        let (_session, msg3) = authenticated
            .finish(pin, device.signing(), &payload)
            .expect("finish handshake");
        msg3
    }

    #[test]
    fn a_finish_proof_over_a_wrong_transcript_hash_is_rejected() {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;
        let mut host = FakeHost::new();
        let device = StaticIdentity::generate();
        let document = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(FIXTURE_SESSION_PROOF_KEY)
            .unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(&document).unwrap();
        let proof_key = pair.public_key().as_ref().to_vec();
        let (initiator, msg1) =
            begin_handshake_with_authority("chan-a", staged_authority(proof_key));
        let start = handshake_request("req-a-1", "chan-a", msg1);
        let (_, msg2) = host.handshake(&start).expect("channel start");

        let authenticated = initiator.receive(&msg2).expect("authenticate responder");
        let pre_finish = authenticated.pre_finish_transcript_hash();
        // Sign a different transcript hash (what signing `h_final` looks like
        // to a verifier) and prove the fixture Host rejects it.
        let wrong_hash = [0xAAu8; 32];
        assert_ne!(wrong_hash, pre_finish);
        let now = crate::util::now_unix_ms();
        let input = crate::access::http::session_proof_input(
            "session-1",
            "host-1",
            "device-1",
            "chan-a",
            &wrong_hash,
            now,
            now + 60_000,
        );
        let proof = whalerein_proto::SessionProof {
            session_id: "session-1".into(),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            channel_id: "chan-a".into(),
            transcript_hash: wrong_hash.to_vec(),
            issued_at_unix_ms: now,
            expires_at_unix_ms: now + 60_000,
            signature: pair.sign(input.as_bytes()).as_ref().to_vec(),
        };
        let pin = host.identity.signing().public_key().fingerprint();
        let msg3 = finish_with_proof(&device, authenticated, &pin, proof);
        let finish = handshake_request("req-a-2", "chan-a", msg3);
        assert_eq!(
            host.handshake(&finish).expect_err("wrong hash is rejected"),
            ErrorCode::Unauthorized
        );
        assert!(host.channel.is_none(), "no channel may be installed");
    }

    #[test]
    fn a_finish_proof_without_a_staged_authority_is_rejected() {
        use base64::Engine as _;
        let mut host = FakeHost::new();
        let device = StaticIdentity::generate();
        let (initiator, msg1) = begin_handshake("chan-a");
        let start = handshake_request("req-a-1", "chan-a", msg1);
        let (_, msg2) = host.handshake(&start).expect("channel start");
        let authenticated = initiator.receive(&msg2).expect("authenticate responder");
        let pre_finish = authenticated.pre_finish_transcript_hash();
        let document = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(FIXTURE_SESSION_PROOF_KEY)
            .unwrap();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(&document).unwrap();
        let now = crate::util::now_unix_ms();
        let input = crate::access::http::session_proof_input(
            "session-1",
            "host-1",
            "device-1",
            "chan-a",
            &pre_finish,
            now,
            now + 60_000,
        );
        let proof = whalerein_proto::SessionProof {
            session_id: "session-1".into(),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            channel_id: "chan-a".into(),
            transcript_hash: pre_finish.to_vec(),
            issued_at_unix_ms: now,
            expires_at_unix_ms: now + 60_000,
            signature: pair.sign(input.as_bytes()).as_ref().to_vec(),
        };
        let pin = host.identity.signing().public_key().fingerprint();
        let msg3 = finish_with_proof(&device, authenticated, &pin, proof);
        let finish = handshake_request("req-a-2", "chan-a", msg3);
        assert_eq!(
            host.handshake(&finish).expect_err("proof without a permit"),
            ErrorCode::Unauthorized
        );
    }

    #[test]
    fn retried_and_overlapping_handshakes_are_idempotent_and_channel_scoped() {
        let mut host = FakeHost::new();
        let device = StaticIdentity::generate();

        // First channel: start the handshake, then replay the same request id.
        let (init_a, msg1_a) = begin_handshake("chan-a");
        let start_a = handshake_request("req-a-1", "chan-a", msg1_a.clone());
        let first_a = host.handshake(&start_a).expect("channel a start");
        let retried_a = host.handshake(&start_a).expect("channel a retry");
        assert_eq!(
            first_a.1, retried_a.1,
            "an at-least-once retry must return the recorded response"
        );
        assert_eq!(
            host.channel_handshake_steps, 1,
            "a retry must not advance the responder a second time"
        );

        // A second channel starts while the first is still pending. The
        // per-channel state must keep both handshakes alive.
        let (init_b, msg1_b) = begin_handshake("chan-b");
        let start_b = handshake_request("req-b-1", "chan-b", msg1_b.clone());
        let first_b = host.handshake(&start_b).expect("channel b start");
        let retried_b = host.handshake(&start_b).expect("channel b retry");
        assert_eq!(first_b.1, retried_b.1);
        assert_eq!(host.channel_handshake_steps, 2);

        // Complete channel a. It becomes the one active encrypted channel.
        let msg3_a = complete_handshake(&host, &device, init_a, &first_a.1);
        let finish_a = handshake_request("req-a-2", "chan-a", msg3_a);
        assert!(host
            .handshake(&finish_a)
            .expect("channel a completion")
            .1
            .is_empty());
        assert_eq!(host.channel_id().as_deref(), Some("chan-a"));

        // Replaying the completion is a no-op, not a second responder step.
        assert!(host
            .handshake(&finish_a)
            .expect("channel a completion retry")
            .1
            .is_empty());
        assert_eq!(host.channel_id().as_deref(), Some("chan-a"));

        // Channel b completes later and deterministically replaces channel a.
        let msg3_b = complete_handshake(&host, &device, init_b, &first_b.1);
        host.handshake(&handshake_request("req-b-2", "chan-b", msg3_b))
            .expect("channel b completion");
        assert_eq!(host.channel_id().as_deref(), Some("chan-b"));

        // A stale retry of channel a's completion cannot restore the old
        // channel now that the active channel moved to b.
        host.handshake(&finish_a)
            .expect("channel a completion replay");
        assert_eq!(host.channel_id().as_deref(), Some("chan-b"));
        assert_eq!(host.channel_handshake_steps, 4);
    }

    #[test]
    fn a_different_channel_retry_never_consumes_the_pending_handshake() {
        let mut host = FakeHost::new();
        let device = StaticIdentity::generate();

        let (init_a, msg1_a) = begin_handshake("chan-a");
        let start_a = handshake_request("req-a-1", "chan-a", msg1_a);
        let ready_a = host.handshake(&start_a).expect("channel a start").1;

        // Replaying channel a's start after another channel opened must still
        // return the originally recorded ready message.
        let (init_b, msg1_b) = begin_handshake("chan-b");
        let ready_b = host
            .handshake(&handshake_request("req-b-1", "chan-b", msg1_b))
            .expect("channel b start")
            .1;
        let replay_a = host
            .handshake(&start_a)
            .expect("channel a start replay after overlap")
            .1;
        assert_eq!(replay_a, ready_a);

        // Both pending responders are still usable, in either order.
        let msg3_b = complete_handshake(&host, &device, init_b, &ready_b);
        host.handshake(&handshake_request("req-b-2", "chan-b", msg3_b))
            .expect("channel b completion");
        assert_eq!(host.channel_id().as_deref(), Some("chan-b"));

        let msg3_a = complete_handshake(&host, &device, init_a, &ready_a);
        host.handshake(&handshake_request("req-a-2", "chan-a", msg3_a))
            .expect("channel a completion after overlap");
        assert_eq!(host.channel_id().as_deref(), Some("chan-a"));
    }
}
