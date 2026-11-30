//! Authorized DSH Web peer: launch-token exchange, unary RPC and stream mux.
//!
//! Verified against DSH 0.2.2-rc.1:
//! - `GET /connect?token=…&interactions=none` mints an authority-bound API
//!   cookie and redirects to the mux (`dsh-client-connection/src/browser-auth`,
//!   compiled at `lib/index.js:519-540`).
//! - Unary calls are `POST /api/<endpoint>` with a
//!   `{type:"client-request",rpcId,method,payload}` envelope
//!   (`dsh-client-connection/src/rpc-host`, `lib/index.js:880-950`).
//! - Streams share `/api/remote.mux` text frames
//!   (`dsh-api-gateway/src/stream-protocol`).
//!
//! No endpoint is inferred: every method name used by the connector appears in
//! an installed `typert.remote-client.d.ts` descriptor.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::protocol::{RpcRequest, RpcResponse, RpcResult, WebPeer};

type StreamTable = Arc<Mutex<HashMap<String, mpsc::Sender<Result<Value, WebError>>>>>;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MUX_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MUX_FRAME_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, thiserror::Error)]
pub enum WebError {
    #[error("Web peer is offline or unreachable")]
    Transport,
    #[error("Web peer rejected the launch credential")]
    Unauthorized,
    #[error("Web peer handshake failed: {0}")]
    Handshake(String),
    #[error("Web peer protocol violation: {0}")]
    Protocol(String),
    #[error("Web peer call {endpoint} failed: {code}: {message}")]
    Rpc {
        endpoint: String,
        code: String,
        message: String,
    },
    #[error("Web peer stream failed: {0}")]
    Stream(String),
}

impl WebError {
    pub fn code(&self) -> &str {
        match self {
            Self::Rpc { code, .. } => code,
            Self::Transport => "transport",
            Self::Unauthorized => "unauthorized",
            Self::Handshake(_) => "handshake",
            Self::Protocol(_) => "protocol",
            Self::Stream(_) => "stream",
        }
    }
}

/// One authenticated Web peer bound to an exact bridge incarnation.
pub struct WebPeerSession {
    client: reqwest::Client,
    origin: Url,
    base: String,
    cookie: String,
    instance_id: String,
    bridge_version: String,
    dsh_version: String,
    mux: tokio::sync::Mutex<Option<Arc<MuxClient>>>,
}

impl std::fmt::Debug for WebPeerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebPeerSession")
            .field("origin", &self.origin.origin().ascii_serialization())
            .field("instance_id", &self.instance_id)
            .field("bridge_version", &self.bridge_version)
            .finish_non_exhaustive()
    }
}

impl WebPeerSession {
    /// Exchange the plugin's fresh authenticated URL for an API cookie.
    ///
    /// The launch token is consumed here and never stored or logged.
    pub async fn connect(peer: &WebPeer, expected_hub_instance: &str) -> Result<Self, WebError> {
        if peer.instance_id != expected_hub_instance {
            return Err(WebError::Handshake(
                "Web peer belongs to a different bridge incarnation".into(),
            ));
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|_| WebError::Handshake("HTTP client unavailable".into()))?;
        let mut url =
            Url::parse(&peer.url).map_err(|_| WebError::Handshake("invalid URL".into()))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(WebError::Handshake("unsupported URL scheme".into()));
        }
        if !url.host_str().is_some_and(is_loopback_host) {
            return Err(WebError::Handshake(
                "DSH Web peer must be served on loopback".into(),
            ));
        }
        let token = url
            .query_pairs()
            .filter(|(key, _)| key == "token")
            .map(|(_, value)| value.to_string())
            .collect::<Vec<_>>();
        if token.len() != 1 || token[0].is_empty() {
            return Err(WebError::Handshake(
                "launch URL must carry exactly one token".into(),
            ));
        }
        let token = token.into_iter().next().unwrap_or_default();

        let base = base_path(&url);
        url.set_query(None);
        url.set_fragment(None);
        let origin = Url::parse(&format!(
            "{}://{}{}",
            url.scheme(),
            url.host_str()
                .map(|host| {
                    if host.contains(':') {
                        format!("[{host}]")
                    } else {
                        host.to_string()
                    }
                })
                .unwrap_or_default(),
            url.port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default()
        ))
        .map_err(|_| WebError::Handshake("invalid origin".into()))?;

        let mut connect = origin
            .join(&format!("{base}connect"))
            .map_err(|_| WebError::Handshake("invalid connect path".into()))?;
        connect
            .query_pairs_mut()
            .append_pair("token", &token)
            .append_pair("interactions", "none");
        let response = client
            .get(connect)
            .send()
            .await
            .map_err(|_| WebError::Transport)?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(WebError::Unauthorized);
        }
        if status != reqwest::StatusCode::FOUND && status != reqwest::StatusCode::SEE_OTHER {
            return Err(WebError::Handshake(format!(
                "connect returned HTTP {}",
                status.as_u16()
            )));
        }
        if let Some(location) = response.headers().get(reqwest::header::LOCATION) {
            let location = location.to_str().unwrap_or_default();
            if !location.ends_with("api/remote.mux") {
                return Err(WebError::Handshake(
                    "connect did not redirect to the Remote mux".into(),
                ));
            }
        } else {
            return Err(WebError::Handshake(
                "connect response carried no mux destination".into(),
            ));
        }
        let cookies: Vec<String> = response
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            })
            .filter(|value| !value.is_empty())
            .collect();
        if cookies.len() != 1 || cookies[0].contains(['\r', '\n']) {
            return Err(WebError::Handshake(
                "connect did not issue exactly one session cookie".into(),
            ));
        }

        Ok(Self {
            client,
            origin,
            base,
            cookie: cookies.into_iter().next().unwrap_or_default(),
            instance_id: peer.instance_id.clone(),
            bridge_version: peer.bridge_version.clone(),
            dsh_version: peer.dsh_version.clone(),
            mux: tokio::sync::Mutex::new(None),
        })
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    pub fn bridge_version(&self) -> &str {
        &self.bridge_version
    }

    pub fn dsh_version(&self) -> &str {
        &self.dsh_version
    }

    /// Unary Remote call. Callers must not retry a mutation after a transport
    /// error; only a `401` response proves the call was not dispatched.
    pub async fn call(&self, endpoint: &str, payload: Value) -> Result<Value, WebError> {
        if !valid_endpoint(endpoint) {
            return Err(WebError::Protocol("invalid endpoint".into()));
        }
        let rpc_id = uuid_like();
        let body = serde_json::to_vec(&RpcRequest {
            kind: "client-request",
            rpc_id: rpc_id.clone(),
            method: endpoint,
            payload: serde_json::json!({ "args": payload }),
        })
        .map_err(|_| WebError::Protocol("request is not JSON".into()))?;
        let url = self
            .origin
            .join(&format!("{base}api/{endpoint}", base = self.base))
            .map_err(|_| WebError::Protocol("invalid endpoint URL".into()))?;
        let response = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::COOKIE, &self.cookie)
            .body(body)
            .send()
            .await
            .map_err(|_| WebError::Transport)?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(WebError::Unauthorized);
        }
        if !status.is_success() {
            return Err(WebError::Transport);
        }
        let envelope: RpcResponse = response.json().await.map_err(|_| {
            WebError::Protocol("server response is not a Connection envelope".into())
        })?;
        if envelope.kind != "server-response" || envelope.rpc_id != rpc_id {
            return Err(WebError::Protocol(
                "server response did not correlate".into(),
            ));
        }
        match envelope.result {
            RpcResult::Ok { value } => Ok(value),
            RpcResult::Err { error } => Err(WebError::Rpc {
                endpoint: endpoint.to_string(),
                code: error.code,
                message: crate::channel::sanitize(&error.message),
            }),
        }
    }

    /// Shared mux client for every logical stream of this cookie. DSH admits one
    /// API WebSocket per cookie (`dsh-client-connection` connect cleanup), so
    /// streams must share it.
    pub async fn mux(&self) -> Result<Arc<MuxClient>, WebError> {
        let mut guard = self.mux.lock().await;
        if let Some(existing) = guard.as_ref() {
            if existing.is_alive() {
                return Ok(existing.clone());
            }
        }
        let client = MuxClient::connect(self.ws_url()?, self.cookie.clone()).await?;
        *guard = Some(client.clone());
        Ok(client)
    }

    /// Drop the cached mux so the next stream opens a fresh socket.
    pub async fn reset_mux(&self) {
        *self.mux.lock().await = None;
    }

    fn ws_url(&self) -> Result<String, WebError> {
        let scheme = match self.origin.scheme() {
            "https" => "wss",
            _ => "ws",
        };
        let host = self
            .origin
            .host_str()
            .ok_or_else(|| WebError::Protocol("origin has no host".into()))?;
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let port = self
            .origin
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        Ok(format!(
            "{scheme}://{host}{port}{base}api/remote.mux",
            base = self.base
        ))
    }
}

/// One logical stream on the shared mux.
pub struct MuxStream {
    rx: mpsc::Receiver<Result<Value, WebError>>,
    cancel: mpsc::Sender<ClientFrame>,
    stream_id: String,
    streams: StreamTable,
    finished: bool,
}

impl MuxStream {
    pub async fn next(&mut self) -> Option<Result<Value, WebError>> {
        match self.rx.recv().await {
            Some(Ok(value)) => Some(Ok(value)),
            Some(Err(error)) => {
                self.finished = true;
                Some(Err(error))
            }
            None => {
                self.finished = true;
                None
            }
        }
    }

    pub async fn close(mut self) {
        self.finished = true;
        self.send_cancel().await;
    }

    async fn send_cancel(&mut self) {
        if let Ok(mut map) = self.streams.lock() {
            map.remove(&self.stream_id);
        }
        let _ = self
            .cancel
            .send(ClientFrame {
                kind: "cancel",
                stream_id: self.stream_id.clone(),
                endpoint: None,
                payload: None,
            })
            .await;
    }
}

impl Drop for MuxStream {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.cancel.try_send(ClientFrame {
                kind: "cancel",
                stream_id: self.stream_id.clone(),
                endpoint: None,
                payload: None,
            });
        }
        if let Ok(mut map) = self.streams.lock() {
            map.remove(&self.stream_id);
        }
    }
}

#[derive(Clone, Debug)]
struct ClientFrame {
    kind: &'static str,
    stream_id: String,
    endpoint: Option<String>,
    payload: Option<Value>,
}

impl ClientFrame {
    fn to_json(&self) -> Value {
        match self.kind {
            "open" => serde_json::json!({
                "type": "open",
                "streamId": self.stream_id,
                "endpoint": self.endpoint,
                "payload": self.payload,
            }),
            "cancel" => serde_json::json!({
                "type": "cancel",
                "streamId": self.stream_id,
            }),
            _ => serde_json::json!({
                "type": "end",
                "streamId": self.stream_id,
            }),
        }
    }
}

pub struct MuxClient {
    tx: mpsc::Sender<ClientFrame>,
    streams: StreamTable,
    alive: Arc<AtomicBool>,
    next_stream: AtomicU64,
}

impl MuxClient {
    async fn connect(url: String, cookie: String) -> Result<Arc<Self>, WebError> {
        let mut request = url
            .into_client_request()
            .map_err(|_| WebError::Protocol("invalid mux URL".into()))?;
        request.headers_mut().insert(
            "cookie",
            cookie
                .parse()
                .map_err(|_| WebError::Protocol("invalid cookie".into()))?,
        );
        let (socket, _) = tokio::time::timeout(
            MUX_CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async(request),
        )
        .await
        .map_err(|_| WebError::Transport)?
        .map_err(|_| WebError::Transport)?;
        let (mut sink, mut source) = socket.split();
        let (tx, mut rx) = mpsc::channel::<ClientFrame>(32);
        let streams: StreamTable = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let writer_alive = alive.clone();
        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                let text = frame.to_json().to_string();
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            writer_alive.store(false, Ordering::SeqCst);
            let _ = sink.close().await;
        });
        let reader_alive = alive.clone();
        let reader_streams = streams.clone();
        tokio::spawn(async move {
            while let Some(message) = source.next().await {
                let text = match message {
                    Ok(Message::Text(text)) => text.to_string(),
                    Ok(Message::Binary(_)) => continue,
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                if text.len() > MUX_FRAME_LIMIT {
                    break;
                }
                let value: Value = match serde_json::from_str(&text) {
                    Ok(value) => value,
                    Err(_) => break,
                };
                let stream_id = value
                    .get("streamId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let Some(stream_id) = stream_id else {
                    break;
                };
                let sender = reader_streams
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&stream_id).cloned());
                let Some(sender) = sender else {
                    continue;
                };
                match value.get("type").and_then(Value::as_str) {
                    Some("item") => {
                        let item = value.get("value").cloned().unwrap_or(Value::Null);
                        let _ = sender.send(Ok(item)).await;
                    }
                    Some("error") => {
                        let code = value
                            .get("error")
                            .and_then(|error| error.get("code"))
                            .and_then(Value::as_str)
                            .unwrap_or("gateway/internal");
                        let message = value
                            .get("error")
                            .and_then(|error| error.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("stream failed");
                        let _ = sender
                            .send(Err(WebError::Rpc {
                                endpoint: stream_id.clone(),
                                code: code.to_string(),
                                message: crate::channel::sanitize(message),
                            }))
                            .await;
                    }
                    Some("end") => {}
                    _ => break,
                }
                if value.get("type").and_then(Value::as_str) != Some("item") {
                    if let Ok(mut map) = reader_streams.lock() {
                        map.remove(&stream_id);
                    }
                }
            }
            reader_alive.store(false, Ordering::SeqCst);
            if let Ok(mut map) = reader_streams.lock() {
                for (_, sender) in map.drain() {
                    let _ = sender.try_send(Err(WebError::Stream("mux connection closed".into())));
                }
            }
        });
        Ok(Arc::new(Self {
            tx,
            streams,
            alive,
            next_stream: AtomicU64::new(1),
        }))
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Open one logical stream. The returned handle owns its downlink; dropping
    /// it sends a `cancel` frame.
    pub async fn open(
        &self,
        endpoint: &str,
        payload: Value,
        capacity: usize,
    ) -> Result<MuxStream, WebError> {
        if !valid_endpoint(endpoint) {
            return Err(WebError::Protocol("invalid endpoint".into()));
        }
        if !self.is_alive() {
            return Err(WebError::Transport);
        }
        let stream_id = format!(
            "{}-{}",
            uuid_like(),
            self.next_stream.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = mpsc::channel(capacity.max(1));
        self.streams
            .lock()
            .map_err(|_| WebError::Protocol("stream table poisoned".into()))?
            .insert(stream_id.clone(), tx);
        self.tx
            .send(ClientFrame {
                kind: "open",
                stream_id: stream_id.clone(),
                endpoint: Some(endpoint.to_string()),
                payload: Some(payload),
            })
            .await
            .map_err(|_| WebError::Transport)?;
        Ok(MuxStream {
            rx,
            cancel: self.tx.clone(),
            stream_id,
            streams: self.streams.clone(),
            finished: false,
        })
    }
}

fn base_path(url: &Url) -> String {
    let path = url.path();
    if path.ends_with('/') {
        path.to_string()
    } else if let Some((parent, _)) = path.rsplit_once('/') {
        format!("{parent}/")
    } else {
        "/".into()
    }
}

fn valid_endpoint(endpoint: &str) -> bool {
    !endpoint.is_empty()
        && endpoint.len() <= 128
        && endpoint.split('/').all(|segment| {
            !segment.is_empty()
                && segment != "."
                && segment != ".."
                && segment.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$' | b'.' | b'-')
                })
        })
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost" || host == "::1" || host == "[::1]" || host.starts_with("127.")
}

fn uuid_like() -> String {
    let mut bytes = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        hex::encode(&bytes[0..4]),
        hex::encode(&bytes[4..6]),
        hex::encode(&bytes[6..8]),
        hex::encode(&bytes[8..10]),
        hex::encode(&bytes[10..16])
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_restricted_to_gateway_segments() {
        assert!(valid_endpoint("session/list"));
        assert!(valid_endpoint("userQuestions/answer"));
        assert!(!valid_endpoint("../secret"));
        assert!(!valid_endpoint("session//list"));
        assert!(!valid_endpoint(""));
    }

    #[test]
    fn base_path_preserves_mounts() {
        let root = Url::parse("http://127.0.0.1:1/?token=x").unwrap();
        assert_eq!(base_path(&root), "/");
        let mount = Url::parse("http://127.0.0.1:1/dsh/app?token=x").unwrap();
        assert_eq!(base_path(&mount), "/dsh/");
    }

    #[test]
    fn loopback_classification_is_strict() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("10.0.0.1"));
        assert!(!is_loopback_host("evil.example"));
    }
}
