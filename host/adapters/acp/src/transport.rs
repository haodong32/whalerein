//! 1:1 stdio NDJSON transport and JSON-RPC correlation for one ACP agent.
//!
//! One `AcpConnection` owns exactly one child process (`<agent> acp`), one
//! stdin writer, one stdout reader and one correlation table. There is no
//! multiplexer and no proxy: multiplexing sessions is the agent's own job over
//! the single ACP stream, exactly as the protocol specifies.
//!
//! The child is spawned with `kill_on_drop(true)`, so dropping the connection
//! reaps it even when the Hub never calls a shutdown path.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex, Notify};

use whalerein_adapter_jsonrpc::{
    read_line, FrameError, PendingRequests, RegisterError, RequestIds,
};

/// Refuse frames larger than this instead of growing without bound.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Bound of the retained stderr tail kept for diagnostics.
pub const STDERR_TAIL_BYTES: usize = 8 * 1024;

/// Bound of the diagnostic excerpt handed to an error message.
pub const STDERR_EXCERPT_BYTES: usize = 1024;

/// Most outstanding correlated requests one agent may have.
const MAX_PENDING_REQUESTS: usize = 256;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("transport closed")]
    Closed,
    #[error("transport io error: {0}")]
    Io(String),
    #[error("transport protocol error: {0}")]
    Protocol(String),
    #[error("transport timed out")]
    Timeout,
}

impl From<std::io::Error> for TransportError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[async_trait]
pub(crate) trait JsonWriter: Send {
    async fn write(&mut self, value: Value) -> Result<(), TransportError>;
}

#[async_trait]
pub(crate) trait JsonReader: Send {
    async fn read(&mut self) -> Result<Option<Value>, TransportError>;
}

pub(crate) struct TransportParts {
    pub writer: Box<dyn JsonWriter>,
    pub reader: Box<dyn JsonReader>,
}

// ---------------------------------------------------------------------------
// Bounded stderr tail. Agent stderr may contain a path or a warning; it never
// belongs in a log line verbatim and never carries user content to the wire.
// ---------------------------------------------------------------------------

/// Bounded, redacted tail of a child's stderr.
#[derive(Clone, Default)]
pub struct StderrTail {
    inner: Arc<Mutex<String>>,
}

impl StderrTail {
    pub(crate) fn push(&self, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        let mut tail = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tail.push_str(&text);
        if tail.len() > STDERR_TAIL_BYTES {
            // Keep the newest complete suffix; stderr is diagnostic only.
            let mut cut = tail.len() - STDERR_TAIL_BYTES;
            while cut < tail.len() && !tail.is_char_boundary(cut) {
                cut += 1;
            }
            *tail = tail.split_off(cut);
        }
    }

    /// Bytes currently retained, for the bounded-memory test.
    #[cfg(test)]
    pub(crate) fn inner_bytes(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// A copy of the retained bytes, for the bounded-memory test.
    #[cfg(test)]
    pub(crate) fn inner_copy(&self) -> Vec<u8> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .into_bytes()
    }

    /// A redacted excerpt safe to embed in an owner-facing error message.
    pub fn excerpt(&self) -> Option<String> {
        let tail = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let redacted = redact(&tail);
        let redacted = redacted.trim();
        if redacted.is_empty() {
            return None;
        }
        let mut end = redacted.len().min(STDERR_EXCERPT_BYTES);
        while end > 0 && !redacted.is_char_boundary(end) {
            end -= 1;
        }
        Some(redacted[..end].trim().to_string())
    }
}

/// Drop every stderr line that could carry a credential.
pub(crate) fn redact(text: &str) -> String {
    const SECRET_MARKERS: &[&str] = &[
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "authorization",
        "bearer",
        "credential",
        "cookie",
    ];
    text.lines()
        .map(str::trim_end)
        .filter(|line| {
            !line.is_empty()
                && !SECRET_MARKERS
                    .iter()
                    .any(|marker| line.to_ascii_lowercase().contains(marker))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Newline-delimited JSON over a spawned child's stdio.
// ---------------------------------------------------------------------------

struct StdioWriter {
    stdin: ChildStdin,
    closed: AtomicBool,
}

#[async_trait]
impl JsonWriter for StdioWriter {
    async fn write(&mut self, value: Value) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(TransportError::Closed);
        }
        let mut line = serde_json::to_vec(&value)
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        if line.len() > MAX_FRAME_BYTES {
            return Err(TransportError::Protocol("frame exceeds limit".into()));
        }
        line.push(b'\n');
        if let Err(error) = self.stdin.write_all(&line).await {
            self.closed.store(true, Ordering::Relaxed);
            return Err(error.into());
        }
        if let Err(error) = self.stdin.flush().await {
            self.closed.store(true, Ordering::Relaxed);
            return Err(error.into());
        }
        Ok(())
    }
}

pub(crate) struct LineReader<R> {
    lines: BufReader<R>,
}

impl<R: AsyncRead + Unpin + Send> LineReader<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            lines: BufReader::new(reader),
        }
    }
}

impl<R: AsyncRead + Unpin + Send> LineReader<R> {
    /// One frame through the `JsonReader` contract, for the framing tests.
    #[cfg(test)]
    pub(crate) async fn read_frame(&mut self) -> Result<Option<Value>, TransportError> {
        <Self as JsonReader>::read(self).await
    }
}

#[async_trait]
impl<R: AsyncRead + Unpin + Send> JsonReader for LineReader<R> {
    async fn read(&mut self) -> Result<Option<Value>, TransportError> {
        loop {
            let frame = match read_line(&mut self.lines, MAX_FRAME_BYTES).await {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(None),
                Err(FrameError::TooLarge) => {
                    return Err(TransportError::Protocol("frame exceeds limit".into()))
                }
                Err(FrameError::Io(error)) => return Err(TransportError::Io(error.to_string())),
            };
            let line = String::from_utf8(frame)
                .map_err(|_| TransportError::Io("stream did not contain valid UTF-8".into()))?;
            let trimmed = line.trim();
            // A blank or whitespace-only line carries no frame. `None` means the
            // stream closed, so this must skip, not report EOF.
            if trimmed.is_empty() {
                continue;
            }
            return serde_json::from_str(trimmed)
                .map(Some)
                .map_err(|error| TransportError::Protocol(error.to_string()));
        }
    }
}

pub(crate) struct StdioTransport {
    pub parts: TransportParts,
    pub child: Child,
    pub stderr: StderrTail,
}

/// Spawn one ACP agent child speaking NDJSON over stdio.
///
/// The agent inherits the owner's environment (its login state and config
/// directory live there) with any entry-supplied overrides applied. Only a
/// bounded, redacted stderr tail is retained for diagnostics.
pub(crate) async fn spawn_stdio(
    command: &Path,
    args: &[String],
    cwd: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<StdioTransport, TransportError> {
    let mut process = tokio::process::Command::new(command);
    process
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    for (key, value) in env {
        process.env(key, value);
    }
    let mut child = process.spawn().map_err(|error| {
        TransportError::Io(format!("could not spawn the agent process: {error}"))
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| TransportError::Io("agent stdin is unavailable".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| TransportError::Io("agent stdout is unavailable".into()))?;
    let stderr = child.stderr.take();
    let tail = StderrTail::default();
    if let Some(mut stderr) = stderr {
        let sink = tail.clone();
        tokio::spawn(async move {
            let mut buffer = [0u8; 4096];
            loop {
                match tokio::io::AsyncReadExt::read(&mut stderr, &mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => sink.push(&buffer[..count]),
                }
            }
        });
    }
    Ok(StdioTransport {
        parts: TransportParts {
            writer: Box::new(StdioWriter {
                stdin,
                closed: AtomicBool::new(false),
            }),
            reader: Box::new(LineReader::new(stdout)),
        },
        child,
        stderr: tail,
    })
}

// ---------------------------------------------------------------------------
// JSON-RPC correlation.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// A transport-level failure. Unlike an [`RpcError`] it proves nothing about
/// whether the agent saw the request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RpcFailure {
    Closed,
    Timeout,
    Io(String),
    Protocol(String),
}

impl RpcFailure {
    pub(crate) fn detail(&self) -> String {
        match self {
            Self::Closed => "the agent connection is closed".into(),
            Self::Timeout => "the agent did not answer in time".into(),
            Self::Io(detail) => format!("agent transport failed: {detail}"),
            Self::Protocol(detail) => format!("agent protocol violation: {detail}"),
        }
    }
}

pub(crate) type RpcReply = Result<Value, RpcError>;

/// A unit of work the connection posts onto its own dispatch loop.
pub(crate) type BoxedWork = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// One frame the agent pushed without being asked, or a response to a request
/// the Hub never made.
pub(crate) enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// Work queued behind every frame the reader already forwarded.
    ///
    /// The transport never produces this. Turn settlement uses it because the
    /// reader task and the dispatcher run concurrently: a `session/prompt`
    /// response can resolve while earlier `session/update` notifications are
    /// still queued, and sealing the turn first would publish `Live::Ended`
    /// ahead of the last chunks and drop them from the committed message.
    /// Posting the settlement onto the same FIFO channel makes it observe every
    /// earlier frame.
    Work(BoxedWork),
}

pub(crate) struct RpcClient {
    writer: AsyncMutex<Option<Box<dyn JsonWriter>>>,
    requests: Arc<PendingRequests<u64, RpcReply>>,
    ids: RequestIds,
    closed: AtomicBool,
    notify: Notify,
    default_timeout: Duration,
}

impl RpcClient {
    /// Start the reader loop and return the correlation client.
    pub(crate) fn start(
        writer: Box<dyn JsonWriter>,
        reader: Box<dyn JsonReader>,
        incoming: mpsc::UnboundedSender<Incoming>,
        default_timeout: Duration,
    ) -> Arc<Self> {
        let client = Arc::new(Self {
            writer: AsyncMutex::new(Some(writer)),
            requests: Arc::new(PendingRequests::new(MAX_PENDING_REQUESTS)),
            ids: RequestIds::default(),
            closed: AtomicBool::new(false),
            notify: Notify::new(),
            default_timeout,
        });
        let weak = Arc::downgrade(&client);
        tokio::spawn(async move { run_reader(weak, reader, incoming).await });
        client
    }

    pub(crate) fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }

    /// Close the correlation table, fail every pending request and wake every
    /// waiter. Idempotent.
    pub(crate) fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.requests.close();
        self.notify.notify_waiters();
    }

    /// Fail every pending request and wake every waiter without closing the
    /// write side. Used by a detaching connection so it can still settle the
    /// approvals the agent is blocked on before the pipe goes away.
    pub(crate) fn fail_pending(&self) {
        self.requests.close();
        self.notify.notify_waiters();
    }

    /// Resolve once the stream is closed, or immediately when it already is.
    pub(crate) async fn wait_closed(&self) {
        if !self.is_alive() {
            return;
        }
        let notified = self.notify.notified();
        if !self.is_alive() {
            return;
        }
        notified.await;
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<RpcReply, RpcFailure> {
        self.request_with_timeout(method, params, Some(self.default_timeout))
            .await
    }

    /// Send one correlated request. `None` waits for the answer without a
    /// deadline, which the prompt and load verbs require: an agent turn is
    /// bounded by the owner, not by a transport deadline.
    pub(crate) async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<RpcReply, RpcFailure> {
        self.request_inner(method, params, timeout, None).await
    }

    /// Send one correlated request and signal `write_ack` as soon as the frame
    /// has been flushed to the agent's stdin (or failed to write).
    pub(crate) async fn request_with_write_ack(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
        write_ack: oneshot::Sender<Result<(), RpcFailure>>,
    ) -> Result<RpcReply, RpcFailure> {
        self.request_inner(method, params, timeout, Some(write_ack))
            .await
    }

    async fn request_inner(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
        write_ack: Option<oneshot::Sender<Result<(), RpcFailure>>>,
    ) -> Result<RpcReply, RpcFailure> {
        if !self.is_alive() {
            if let Some(tx) = write_ack {
                let _ = tx.send(Err(RpcFailure::Closed));
            }
            return Err(RpcFailure::Closed);
        }
        let id = self.ids.next();
        let (_guard, reply) = match self.requests.register(id) {
            Ok(entry) => entry,
            Err(RegisterError::Closed) => {
                if let Some(tx) = write_ack {
                    let _ = tx.send(Err(RpcFailure::Closed));
                }
                return Err(RpcFailure::Closed);
            }
            Err(RegisterError::Busy) => {
                let failure = RpcFailure::Protocol("too many outstanding agent requests".into());
                if let Some(tx) = write_ack {
                    let _ = tx.send(Err(failure.clone()));
                }
                return Err(failure);
            }
        };
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(failure) = self.write_frame(frame).await {
            if let Some(tx) = write_ack {
                let _ = tx.send(Err(failure.clone()));
            }
            return Err(failure);
        }
        if let Some(tx) = write_ack {
            let _ = tx.send(Ok(()));
        }
        let awaited = match timeout {
            Some(duration) => match tokio::time::timeout(duration, reply).await {
                Ok(result) => result,
                Err(_) => return Err(RpcFailure::Timeout),
            },
            None => reply.await,
        };
        awaited.map_err(|_| RpcFailure::Closed)
    }

    /// Send one notification. It has no correlated answer.
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::Closed);
        }
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(frame).await
    }

    /// Answer one agent-initiated request.
    pub(crate) async fn respond(&self, id: &Value, result: Value) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::Closed);
        }
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        self.write_frame(frame).await
    }

    /// Reject one agent-initiated request the adapter does not implement.
    pub(crate) async fn respond_error(
        &self,
        id: &Value,
        code: i64,
        message: &str,
    ) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::Closed);
        }
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        });
        self.write_frame(frame).await
    }

    /// Drop the underlying writer (closing child stdin / sending EOF) without
    /// waiting for all `Arc<RpcClient>` references to be dropped.
    pub(crate) async fn close_writer(&self) {
        let mut writer = self.writer.lock().await;
        drop(writer.take());
    }

    async fn write_frame(&self, frame: Value) -> Result<(), RpcFailure> {
        let mut guard = self.writer.lock().await;
        let Some(writer) = guard.as_mut() else {
            return Err(RpcFailure::Closed);
        };
        match writer.write(frame).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let failure = match error {
                    TransportError::Closed => RpcFailure::Closed,
                    TransportError::Timeout => RpcFailure::Timeout,
                    TransportError::Io(detail) => RpcFailure::Io(detail),
                    TransportError::Protocol(detail) => RpcFailure::Protocol(detail),
                };
                drop(guard);
                self.close();
                Err(failure)
            }
        }
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.requests.close();
        self.notify.notify_waiters();
    }
}

/// Read frames until the stream ends, correlating answers and forwarding
/// agent-initiated traffic to the connection.
async fn run_reader(
    client: std::sync::Weak<RpcClient>,
    mut reader: Box<dyn JsonReader>,
    incoming: mpsc::UnboundedSender<Incoming>,
) {
    loop {
        let frame = match reader.read().await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) => break,
        };
        let Some(object) = frame.as_object() else {
            continue;
        };
        let method = object.get("method").and_then(Value::as_str);
        let id = object.get("id");
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        match (method, id) {
            (Some(method), Some(id)) => {
                // An agent-initiated request always carries a method.
                if incoming
                    .send(Incoming::Request {
                        id: id.clone(),
                        method: method.to_string(),
                        params,
                    })
                    .is_err()
                {
                    break;
                }
            }
            (Some(method), None) => {
                if incoming
                    .send(Incoming::Notification {
                        method: method.to_string(),
                        params,
                    })
                    .is_err()
                {
                    break;
                }
            }
            (None, Some(id)) => {
                let Some(Some(request_id)) = id.as_u64().map(Some) else {
                    // A non-numeric id can only belong to a request the Hub
                    // never sent; dropping it keeps the stream aligned.
                    continue;
                };
                let Some(client) = client.upgrade() else {
                    break;
                };
                let reply = match object.get("error") {
                    Some(Value::Object(error)) => Err(RpcError {
                        code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                        message: error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("agent rejected the request")
                            .to_string(),
                        data: error.get("data").cloned(),
                    }),
                    Some(error) => Err(RpcError {
                        code: 0,
                        message: format!("agent returned a malformed error frame: {error}"),
                        data: None,
                    }),
                    None => Ok(object.get("result").cloned().unwrap_or(Value::Null)),
                };
                client.requests.complete(&request_id, reply);
            }
            (None, None) => continue,
        }
    }
    if let Some(client) = client.upgrade() {
        client.close();
    }
}

/// Monotonic millisecond clock used for approval TTLs and session timestamps.
pub(crate) fn now_unix_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}
