//! Transports for the Codex App Server.
//!
//! Verified framing on `codex-cli 0.130.0`:
//! - `--listen stdio://` speaks newline-delimited JSON (one JSON object per
//!   line) over stdin/stdout.
//! - `--listen unix://PATH` exposes a WebSocket endpoint on a Unix socket; each
//!   WebSocket text frame carries exactly one JSON object. The server creates
//!   the socket with owner-only permissions (`srw-------`).
//! - `--listen ws://IP:PORT` is the same WebSocket framing over TCP.

use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{ChildStderr, ChildStdin};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, WebSocketStream};

/// Refuse frames larger than this instead of growing without bound.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Bounded prefix retained while draining an oversized stdio frame: enough to
/// recover a top-level JSON-RPC header (`id`/`method`/`result`/`error`) without
/// keeping the over-limit body in memory.
const OVERSIZED_HEADER_PREFIX_BYTES: usize = 64 * 1024;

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
    async fn close(&mut self);
}

#[async_trait]
pub(crate) trait JsonReader: Send {
    async fn read(&mut self) -> Result<Option<Value>, TransportError>;
}

pub(crate) struct TransportParts {
    pub writer: Box<dyn JsonWriter>,
    pub reader: Box<dyn JsonReader>,
}

/// Byte-stream trait object used for the WebSocket handshake over either a Unix
/// socket or a TCP stream.
pub(crate) trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

pub(crate) type BoxedIo = Box<dyn AsyncReadWrite>;

// ---------------------------------------------------------------------------
// Newline-delimited JSON over a spawned child's stdio.
// ---------------------------------------------------------------------------

pub(crate) struct StdioWriter {
    stdin: ChildStdin,
}

#[async_trait]
impl JsonWriter for StdioWriter {
    async fn write(&mut self, value: Value) -> Result<(), TransportError> {
        let mut line = serde_json::to_vec(&value)
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        if line.len() > MAX_FRAME_BYTES {
            return Err(TransportError::Protocol("frame exceeds limit".into()));
        }
        line.push(b'\n');
        self.stdin.write_all(&line).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn close(&mut self) {
        let _ = self.stdin.shutdown().await;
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

#[async_trait]
impl<R: AsyncRead + Unpin + Send> JsonReader for LineReader<R> {
    async fn read(&mut self) -> Result<Option<Value>, TransportError> {
        loop {
            let Some(frame) = read_bounded_stdio_line(&mut self.lines).await? else {
                return Ok(None);
            };
            let bytes = match frame {
                BoundedStdioLine::Complete(bytes) => bytes,
                BoundedStdioLine::Oversized { prefix } => {
                    match classify_oversized_stdio_frame(&prefix)? {
                        OversizedStdioFrame::Reply(value) => return Ok(Some(value)),
                        // A notification or server-initiated request has no
                        // pending caller to answer. It cannot be decoded over
                        // the limit, so discard it and keep the stream aligned
                        // for the next frame rather than killing other RPCs.
                        OversizedStdioFrame::Discard => continue,
                    }
                }
            };
            let line = String::from_utf8(bytes)
                .map_err(|_| TransportError::Io("stream did not contain valid UTF-8".into()))?;
            let trimmed = line.trim();
            // A blank or whitespace-only line carries no frame. `None` means
            // the stream closed, so this must skip, not report EOF.
            if trimmed.is_empty() {
                continue;
            }
            return serde_json::from_str(trimmed)
                .map(Some)
                .map_err(|error| TransportError::Protocol(error.to_string()));
        }
    }
}

enum BoundedStdioLine {
    /// A frame of at most `MAX_FRAME_BYTES` payload bytes (framing newline and
    /// trailing EOF removed by the reader).
    Complete(Vec<u8>),
    /// A frame over the limit. Only a bounded prefix was retained; the rest of
    /// the line was drained and discarded without growing memory.
    Oversized { prefix: Vec<u8> },
}

/// Read one newline-delimited frame with bounded memory.
///
/// Semantics match the former `read_line(MAX_FRAME_BYTES + 1)` framing: an
/// exact-limit payload is accepted, one byte more is oversized whether or not
/// the newline/EOF arrived, and a blank line is a complete empty frame. While a
/// frame is over the limit only the first `OVERSIZED_HEADER_PREFIX_BYTES` are
/// kept; the remainder is consumed chunk by chunk until the terminating newline
/// or EOF so the next frame starts at the exact right byte.
async fn read_bounded_stdio_line<R: AsyncRead + Unpin + Send>(
    lines: &mut BufReader<R>,
) -> Result<Option<BoundedStdioLine>, TransportError> {
    let mut payload = Vec::new();
    let mut oversized = false;
    let mut saw_any = false;
    loop {
        let (consume, found_newline) = {
            let available = lines.fill_buf().await?;
            if available.is_empty() {
                break;
            }
            saw_any = true;
            if let Some(newline) = available.iter().position(|&byte| byte == b'\n') {
                let content = &available[..newline];
                if !oversized {
                    if payload.len() + content.len() <= MAX_FRAME_BYTES {
                        payload.extend_from_slice(content);
                    } else {
                        oversized = true;
                        retain_bounded_prefix(&mut payload, content);
                    }
                }
                (newline + 1, true)
            } else {
                let chunk_len = available.len();
                if !oversized {
                    if payload.len() + chunk_len <= MAX_FRAME_BYTES {
                        payload.extend_from_slice(available);
                    } else {
                        oversized = true;
                        retain_bounded_prefix(&mut payload, available);
                    }
                }
                (chunk_len, false)
            }
        };
        lines.consume(consume);
        if found_newline {
            break;
        }
    }
    if !saw_any {
        return Ok(None);
    }
    if oversized {
        Ok(Some(BoundedStdioLine::Oversized { prefix: payload }))
    } else {
        Ok(Some(BoundedStdioLine::Complete(payload)))
    }
}

/// Append as much of `extra` as fits in the bounded header prefix, then
/// truncate whatever was accumulated before the overflow. Called exactly once
/// at the transition from within-limit to oversized.
fn retain_bounded_prefix(payload: &mut Vec<u8>, extra: &[u8]) {
    let room = OVERSIZED_HEADER_PREFIX_BYTES.saturating_sub(payload.len());
    if room > 0 {
        payload.extend_from_slice(&extra[..extra.len().min(room)]);
    }
    payload.truncate(OVERSIZED_HEADER_PREFIX_BYTES);
}

#[derive(Default)]
struct OversizedStdioHeader {
    id: Option<crate::protocol::JsonId>,
    response: bool,
    method: bool,
}

fn skip_json_ws(bytes: &[u8], mut index: usize) -> usize {
    while matches!(bytes.get(index), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        index += 1;
    }
    index
}

/// Parse one JSON string beginning at `start` (which must be `"`). Used only
/// for top-level keys and string ids or for skipping small values before the
/// response header; giant values are never parsed once the header is known.
fn parse_json_string(bytes: &[u8], start: usize) -> Result<(String, usize), ()> {
    if bytes.get(start) != Some(&b'"') {
        return Err(());
    }
    let mut out = String::new();
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => return Ok((out, index + 1)),
            b'\\' => {
                index += 1;
                let escape = *bytes.get(index).ok_or(())?;
                match escape {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = bytes.get(index + 1..index + 5).ok_or(())?;
                        let hex = std::str::from_utf8(hex).map_err(|_| ())?;
                        let code = u32::from_str_radix(hex, 16).map_err(|_| ())?;
                        out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                        index += 4;
                    }
                    _ => return Err(()),
                }
                index += 1;
            }
            0x00..=0x1f => return Err(()),
            _ => {
                // Decode only the next 1..=4 bytes so a UTF-8 codepoint split at
                // the 64 KiB prefix tail cannot invalidate earlier characters
                // (and stays O(1) per character).
                let window = &bytes[index..(index + 4).min(bytes.len())];
                let valid = match std::str::from_utf8(window) {
                    Ok(s) => s,
                    Err(err) if err.valid_up_to() > 0 => {
                        std::str::from_utf8(&window[..err.valid_up_to()]).map_err(|_| ())?
                    }
                    Err(_) => return Err(()),
                };
                let ch = valid.chars().next().ok_or(())?;
                out.push(ch);
                index += ch.len_utf8();
            }
        }
    }
    Err(())
}

/// Skip one complete JSON value inside the bounded prefix. Only small values
/// (for example `jsonrpc` or an `error` object before `id`) need this path.
fn skip_json_value(bytes: &[u8], start: usize) -> Result<usize, ()> {
    let index = skip_json_ws(bytes, start);
    match bytes.get(index) {
        Some(b'"') => Ok(parse_json_string(bytes, index)?.1),
        Some(b'{' | b'[') => {
            let mut depth = 0usize;
            let mut cursor = index;
            while cursor < bytes.len() {
                match bytes[cursor] {
                    b'"' => {
                        cursor = parse_json_string(bytes, cursor)?.1;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Ok(cursor + 1);
                        }
                    }
                    _ => {}
                }
                cursor += 1;
            }
            Err(())
        }
        Some(_) => {
            let mut cursor = index;
            while cursor < bytes.len()
                && !matches!(
                    bytes[cursor],
                    b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t'
                )
            {
                cursor += 1;
            }
            if cursor == index {
                Err(())
            } else {
                Ok(cursor)
            }
        }
        None => Err(()),
    }
}

fn parse_json_id(bytes: &[u8], start: usize) -> Result<(crate::protocol::JsonId, usize), ()> {
    let index = skip_json_ws(bytes, start);
    if bytes.get(index) == Some(&b'"') {
        let (text, next) = parse_json_string(bytes, index)?;
        return Ok((crate::protocol::JsonId::Text(text), next));
    }
    let mut cursor = index;
    while cursor < bytes.len()
        && !matches!(
            bytes[cursor],
            b',' | b'}' | b']' | b' ' | b'\n' | b'\r' | b'\t'
        )
    {
        cursor += 1;
    }
    if cursor == index {
        return Err(());
    }
    let raw = std::str::from_utf8(&bytes[index..cursor]).map_err(|_| ())?;
    let number = raw.parse::<i64>().map_err(|_| ())?;
    Ok((crate::protocol::JsonId::Number(number), cursor))
}

/// Recover a bounded top-level header from an oversized frame prefix without
/// materializing the over-limit value.
///
/// Returns as soon as the frame is known to be a response with an `id`
/// (`{"id":...,"result":...}` / `"error"`) or a method-bearing notification /
/// server request (`"method"`). For a response the giant `result`/`error` value
/// is not parsed at all once its key is seen after `id`, so a 64 KiB prefix is
/// enough regardless of reply size. Only an id that appears *after* an
/// already-over-limit value (or a non-RPC object) is uncorrelatable here.
fn probe_oversized_stdio_header(prefix: &[u8]) -> Result<OversizedStdioHeader, ()> {
    let mut index = skip_json_ws(prefix, 0);
    if prefix.get(index) != Some(&b'{') {
        return Err(());
    }
    index += 1;
    let mut header = OversizedStdioHeader::default();
    loop {
        index = skip_json_ws(prefix, index);
        match prefix.get(index) {
            Some(b'}') => return Ok(header),
            Some(b',') => {
                index += 1;
                continue;
            }
            Some(b'"') => {
                let (key, next) = parse_json_string(prefix, index)?;
                index = skip_json_ws(prefix, next);
                if prefix.get(index) != Some(&b':') {
                    return Err(());
                }
                index = skip_json_ws(prefix, index + 1);
                match key.as_str() {
                    "id" => {
                        let (id, next) = parse_json_id(prefix, index)?;
                        header.id = Some(id);
                        index = next;
                        if header.response || header.method {
                            return Ok(header);
                        }
                    }
                    "method" => {
                        // Do not parse params: only the fact that this is not
                        // a reply is needed.
                        header.method = true;
                        return Ok(header);
                    }
                    "result" | "error" => {
                        header.response = true;
                        if header.id.is_some() || header.method {
                            // Return before touching the over-limit value.
                            return Ok(header);
                        }
                        index = skip_json_value(prefix, index)?;
                    }
                    _ => {
                        index = skip_json_value(prefix, index)?;
                    }
                }
            }
            _ => return Err(()),
        }
    }
}

enum OversizedStdioFrame {
    Reply(Value),
    Discard,
}

fn classify_oversized_stdio_frame(prefix: &[u8]) -> Result<OversizedStdioFrame, TransportError> {
    let header = probe_oversized_stdio_header(prefix)
        .map_err(|_| TransportError::Protocol("frame exceeds limit".into()))?;
    if header.method {
        return Ok(OversizedStdioFrame::Discard);
    }
    if header.response {
        if let Some(id) = header.id {
            return Ok(OversizedStdioFrame::Reply(serde_json::json!({
                "id": id,
                "error": {
                    "code": crate::protocol::OVERSIZED_REPLY_CODE,
                    "message": crate::protocol::OVERSIZED_REPLY_MESSAGE,
                }
            })));
        }
    }
    // A non-RPC oversized object (or an uncorrelatable response header) stays
    // a fatal protocol error, matching malformed-frame handling; valid RPC
    // replies/notifications above never tear down the connection.
    Err(TransportError::Protocol("frame exceeds limit".into()))
}

pub(crate) struct StdioTransport {
    pub parts: TransportParts,
    pub child: tokio::process::Child,
}

/// Spawn `codex app-server --listen stdio://` and expose its stdio as a
/// transport. `codex_home` becomes `CODEX_HOME`, so the child serves the
/// user's own profile. The returned child is owned by the caller and
/// [`crate::connection::CodexConnection`] keeps it with `kill_on_drop(true)`:
/// detaching the connection always reaps the process.
pub(crate) fn spawn_stdio(
    binary: &Path,
    codex_home: &Path,
) -> Result<StdioTransport, TransportError> {
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("app-server")
        .arg("--listen")
        .arg("stdio://")
        .env("CODEX_HOME", codex_home)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| TransportError::Io(error.to_string()))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| TransportError::Protocol("missing child stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| TransportError::Protocol("missing child stdout".into()))?;
    if let Some(stderr) = child.stderr.take() {
        spawn_stderr_drain(stderr);
    }
    Ok(StdioTransport {
        parts: TransportParts {
            writer: Box::new(StdioWriter { stdin }),
            reader: Box::new(LineReader::new(stdout)),
        },
        child,
    })
}

fn spawn_stderr_drain(mut stderr: ChildStderr) {
    tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        loop {
            match tokio::io::AsyncReadExt::read(&mut stderr, &mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
}

// ---------------------------------------------------------------------------
// WebSocket over Unix socket or TCP.
// ---------------------------------------------------------------------------

type WsSink = SplitSink<WebSocketStream<BoxedIo>, Message>;
type WsStream = SplitStream<WebSocketStream<BoxedIo>>;

struct WsWriter {
    sink: WsSink,
}

#[async_trait]
impl JsonWriter for WsWriter {
    async fn write(&mut self, value: Value) -> Result<(), TransportError> {
        let text = serde_json::to_string(&value)
            .map_err(|error| TransportError::Protocol(error.to_string()))?;
        if text.len() > MAX_FRAME_BYTES {
            return Err(TransportError::Protocol("frame exceeds limit".into()));
        }
        self.sink
            .send(Message::Text(text.into()))
            .await
            .map_err(|error| TransportError::Io(error.to_string()))
    }

    async fn close(&mut self) {
        let _ = self.sink.close().await;
    }
}

struct WsReader {
    stream: WsStream,
}

fn websocket_json(bytes: &[u8], limit: usize) -> Result<Value, TransportError> {
    if bytes.len() <= limit {
        return serde_json::from_slice(bytes)
            .map_err(|error| TransportError::Protocol(error.to_string()));
    }
    // A single oversized RPC reply belongs to one caller. Recover its
    // correlation ID without materializing the result or closing other RPCs.
    #[derive(serde::Deserialize)]
    struct Header {
        id: crate::protocol::JsonId,
        method: Option<serde::de::IgnoredAny>,
        result: Option<serde::de::IgnoredAny>,
        error: Option<serde::de::IgnoredAny>,
    }
    if let Ok(header) = serde_json::from_slice::<Header>(bytes) {
        if header.method.is_none() && (header.result.is_some() || header.error.is_some()) {
            return Ok(serde_json::json!({
                "id": header.id,
                "error": {
                    "code": crate::protocol::OVERSIZED_REPLY_CODE,
                    "message": crate::protocol::OVERSIZED_REPLY_MESSAGE,
                }
            }));
        }
    }
    Err(TransportError::Protocol("frame exceeds limit".into()))
}

#[async_trait]
impl JsonReader for WsReader {
    async fn read(&mut self) -> Result<Option<Value>, TransportError> {
        loop {
            let message = match self.stream.next().await {
                Some(Ok(message)) => message,
                Some(Err(error)) => return Err(TransportError::Io(error.to_string())),
                None => return Ok(None),
            };
            match message {
                Message::Text(text) => {
                    return websocket_json(text.as_bytes(), MAX_FRAME_BYTES).map(Some)
                }
                Message::Binary(bytes) => return websocket_json(&bytes, MAX_FRAME_BYTES).map(Some),
                Message::Close(_) => return Ok(None),
                _ => continue,
            }
        }
    }
}

pub(crate) async fn connect_websocket(io: BoxedIo) -> Result<TransportParts, TransportError> {
    let request = "ws://localhost/"
        .into_client_request()
        .map_err(|error| TransportError::Protocol(error.to_string()))?;
    let (websocket, _response) = client_async(request, io)
        .await
        .map_err(|error| TransportError::Io(error.to_string()))?;
    let (sink, stream) = websocket.split();
    Ok(TransportParts {
        writer: Box::new(WsWriter { sink }),
        reader: Box::new(WsReader { stream }),
    })
}

#[cfg(unix)]
pub(crate) async fn connect_unix_socket(path: &Path) -> Result<TransportParts, TransportError> {
    let stream = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|error| TransportError::Io(error.to_string()))?;
    connect_websocket(Box::new(stream)).await
}

pub(crate) async fn connect_tcp(url: &str) -> Result<TransportParts, TransportError> {
    let address = url
        .strip_prefix("ws://")
        .ok_or_else(|| TransportError::Protocol("only ws:// endpoints are supported".into()))?;
    let stream = TcpStream::connect(address)
        .await
        .map_err(|error| TransportError::Io(error.to_string()))?;
    connect_websocket(Box::new(stream)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use whalerein_adapter_jsonrpc::read_line;

    #[test]
    fn oversized_websocket_response_preserves_the_request_id() {
        let response = br#"{"id":42,"result":{"data":"payload"}}"#;
        let reply = websocket_json(response, 16).unwrap();
        assert_eq!(reply["id"], 42);
        assert!(reply.get("error").is_some());
        assert!(reply.get("result").is_none());
    }

    #[tokio::test]
    async fn line_reader_reads_one_json_object_per_line() {
        let (client, server) = tokio::io::duplex(1024);
        tokio::spawn(async move {
            let mut server = server;
            server
                .write_all(b"{\"id\":1,\"result\":{}}\n\n  \t \n{\"method\":\"x\"}\n")
                .await
                .unwrap();
        });
        let mut reader = LineReader::new(client);
        let first = reader.read().await.unwrap().unwrap();
        assert_eq!(first["id"], 1);
        // A blank or whitespace-only NDJSON line is not end of stream: the
        // caller only sees `None` when the peer actually closes the stream.
        let second = reader
            .read()
            .await
            .unwrap()
            .expect("a blank NDJSON line must be skipped, not reported as EOF");
        assert_eq!(second["method"], "x");
        assert!(reader.read().await.unwrap().is_none());
    }

    /// A blank NDJSON line used to make `LineReader` return `Ok(None)`, which
    /// `RpcClient` treats as transport closure: every pending request failed
    /// and the connection died even though the reply followed on the next
    /// line. Only an actual EOF may close the connection.
    #[tokio::test]
    async fn blank_ndjson_lines_do_not_close_the_rpc_connection() {
        use crate::rpc::RpcClient;
        use tokio::io::{ReadHalf, WriteHalf};

        struct DuplexWriter(WriteHalf<tokio::io::DuplexStream>);

        #[async_trait]
        impl JsonWriter for DuplexWriter {
            async fn write(&mut self, value: Value) -> Result<(), TransportError> {
                let mut line = serde_json::to_vec(&value)
                    .map_err(|error| TransportError::Protocol(error.to_string()))?;
                line.push(b'\n');
                self.0.write_all(&line).await?;
                self.0.flush().await?;
                Ok(())
            }

            async fn close(&mut self) {}
        }

        let (client, server) = tokio::io::duplex(4096);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (server_reader, mut server_writer) = tokio::io::split(server);

        let responder = tokio::spawn(async move {
            let mut lines = BufReader::new(server_reader);
            let request = read_line(&mut lines, 4096)
                .await
                .unwrap()
                .expect("one request frame");
            let request: Value =
                serde_json::from_slice(request.strip_suffix(&b"\n"[..]).unwrap()).unwrap();
            let reply = format!(
                "\n \t \n{{\"id\":{},\"result\":{{\"ok\":true}}}}\n",
                request["id"]
            );
            server_writer.write_all(reply.as_bytes()).await.unwrap();
            server_writer.flush().await.unwrap();
            // Keep the peer's read and write halves open until the caller has
            // checked liveness: closing them here would race an EOF against
            // the assertion.
            (lines, server_writer)
        });

        let reader: ReadHalf<tokio::io::DuplexStream> = client_reader;
        let (rpc, _requests) = RpcClient::start(
            Box::new(DuplexWriter(client_writer)),
            Box::new(LineReader::new(reader)),
            std::time::Duration::from_secs(2),
        );
        let reply = rpc
            .request("ping", serde_json::json!({}))
            .await
            .expect("a blank frame before the reply must not fail the request");
        assert_eq!(reply.unwrap(), serde_json::json!({"ok": true}));
        assert!(rpc.is_alive());
        let _keep_peer_open = responder.await.unwrap();
    }

    /// Build one JSON object padded to exactly `len` payload bytes.
    fn json_payload_of_len(len: usize) -> Vec<u8> {
        let prefix = b"{\"pad\":\"";
        let suffix = b"\"}";
        assert!(len >= prefix.len() + suffix.len());
        let mut payload = Vec::with_capacity(len);
        payload.extend_from_slice(prefix);
        payload.resize(len - suffix.len(), b'a');
        payload.extend_from_slice(suffix);
        payload
    }

    #[tokio::test]
    async fn line_reader_accepts_a_payload_at_the_exact_frame_limit() {
        let mut line = json_payload_of_len(MAX_FRAME_BYTES);
        line.push(b'\n');
        let mut reader = LineReader::new(&line[..]);
        let value = reader
            .read()
            .await
            .expect("a payload of exactly MAX_FRAME_BYTES must be accepted")
            .expect("frame present");
        assert_eq!(
            value["pad"].as_str().map(str::len),
            Some(MAX_FRAME_BYTES - "{\"pad\":\"".len() - "\"}".len())
        );
        assert!(reader.read().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn line_reader_rejects_a_payload_over_the_frame_limit() {
        let mut line = json_payload_of_len(MAX_FRAME_BYTES + 1);
        line.push(b'\n');
        let mut reader = LineReader::new(&line[..]);
        assert!(matches!(
            reader.read().await,
            Err(TransportError::Protocol(detail)) if detail == "frame exceeds limit"
        ));
    }

    #[tokio::test]
    async fn line_reader_rejects_an_unterminated_payload_over_the_frame_limit() {
        let line = json_payload_of_len(MAX_FRAME_BYTES + 1);
        let mut reader = LineReader::new(&line[..]);
        assert!(matches!(
            reader.read().await,
            Err(TransportError::Protocol(detail)) if detail == "frame exceeds limit"
        ));
    }

    #[tokio::test]
    async fn line_reader_rejects_malformed_json() {
        let (client, server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            let mut server = server;
            server.write_all(b"not json\n").await.unwrap();
        });
        let mut reader = LineReader::new(client);
        assert!(matches!(
            reader.read().await,
            Err(TransportError::Protocol(_))
        ));
    }

    #[test]
    fn io_errors_become_transport_io_errors() {
        let error: TransportError = std::io::Error::other("boom").into();
        assert!(matches!(error, TransportError::Io(detail) if detail.contains("boom")));
        assert_eq!(TransportError::Closed.to_string(), "transport closed");
        assert_eq!(TransportError::Timeout.to_string(), "transport timed out");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_transport_round_trips_through_a_child_process() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("echo");
        std::fs::write(&binary, b"#!/bin/sh\nexec cat\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let transport = spawn_stdio(&binary, directory.path()).unwrap();
        let mut parts = transport.parts;
        parts
            .writer
            .write(serde_json::json!({"id": 1}))
            .await
            .unwrap();
        let read = parts.reader.read().await.unwrap().unwrap();
        assert_eq!(read["id"], 1);
        parts.writer.close().await;
        drop(parts.writer);
        assert!(parts.reader.read().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn stdio_transport_reports_a_missing_binary() {
        let directory = tempfile::tempdir().unwrap();
        let result = spawn_stdio(Path::new("/nonexistent/codex"), directory.path());
        assert!(matches!(result, Err(TransportError::Io(_))));
    }

    /// Start a WebSocket echo endpoint over an arbitrary byte stream.
    async fn ws_server<T>(stream: T)
    where
        T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        tokio::spawn(async move {
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(message)) = websocket.next().await {
                match message {
                    Message::Text(text) => {
                        let parsed: Value = serde_json::from_str(&text).unwrap();
                        websocket
                            .send(Message::Text(
                                serde_json::json!({"echo": parsed}).to_string().into(),
                            ))
                            .await
                            .unwrap();
                    }
                    Message::Close(frame) => {
                        let _ = websocket.send(Message::Close(frame)).await;
                        // Give the peer a moment to read the close frame before
                        // the duplex endpoint is dropped.
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        break;
                    }
                    _ => {}
                }
            }
        });
    }

    #[tokio::test]
    async fn websocket_transport_writes_and_reads_text_frames() {
        let (client, server) = tokio::io::duplex(1 << 16);
        ws_server(server).await;
        let mut parts = connect_websocket(Box::new(client)).await.unwrap();
        parts
            .writer
            .write(serde_json::json!({"n": 1}))
            .await
            .unwrap();
        let read = parts.reader.read().await.unwrap().unwrap();
        assert_eq!(read["echo"]["n"], 1);
        parts.writer.close().await;
    }

    #[tokio::test]
    async fn websocket_reader_skips_pings_and_accepts_binary_frames() {
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let mut websocket = tokio_tungstenite::accept_async(server).await.unwrap();
            websocket
                .send(Message::Ping(vec![1, 2, 3].into()))
                .await
                .unwrap();
            websocket
                .send(Message::Binary(b"{\"binary\":true}".to_vec().into()))
                .await
                .unwrap();
            websocket.send(Message::Close(None)).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        });
        let mut parts = connect_websocket(Box::new(client)).await.unwrap();
        let read = parts.reader.read().await.unwrap().unwrap();
        assert_eq!(read["binary"], true);
        assert!(parts.reader.read().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn websocket_reader_rejects_malformed_json_frames() {
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(async move {
            let mut websocket = tokio_tungstenite::accept_async(server).await.unwrap();
            websocket
                .send(Message::Text("not json".into()))
                .await
                .unwrap();
        });
        let mut parts = connect_websocket(Box::new(client)).await.unwrap();
        assert!(matches!(
            parts.reader.read().await,
            Err(TransportError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn websocket_handshake_failure_is_reported() {
        let (client, server) = tokio::io::duplex(64);
        drop(server);
        assert!(matches!(
            connect_websocket(Box::new(client)).await,
            Err(TransportError::Io(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_connect_reports_missing_endpoint_and_reaches_a_listener() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.sock");
        assert!(matches!(
            connect_unix_socket(&missing).await,
            Err(TransportError::Io(_))
        ));

        let listener = tokio::net::UnixListener::bind(&missing).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            ws_server(stream).await;
        });
        let mut parts = connect_unix_socket(&missing).await.unwrap();
        parts
            .writer
            .write(serde_json::json!({"ok": true}))
            .await
            .unwrap();
        assert_eq!(
            parts.reader.read().await.unwrap().unwrap()["echo"]["ok"],
            true
        );
    }

    #[tokio::test]
    async fn tcp_connect_rejects_non_ws_schemes_and_refused_ports() {
        assert!(matches!(
            connect_tcp("http://127.0.0.1:1").await,
            Err(TransportError::Protocol(_))
        ));
        assert!(matches!(
            connect_tcp("ws://127.0.0.1:1").await,
            Err(TransportError::Io(_))
        ));
    }

    #[tokio::test]
    async fn tcp_connect_reaches_a_local_websocket_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            ws_server(stream).await;
        });
        let mut parts = connect_tcp(&format!("ws://{address}")).await.unwrap();
        parts
            .writer
            .write(serde_json::json!({"tcp": 1}))
            .await
            .unwrap();
        assert_eq!(
            parts.reader.read().await.unwrap().unwrap()["echo"]["tcp"],
            1
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_stdio_transport_reaps_the_child() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fake-codex");
        std::fs::write(&binary, b"#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let pid_path = directory.path().join("pid");
        std::fs::write(
            &binary,
            format!("#!/bin/sh\necho $$ > {}\nsleep 30\n", pid_path.display()),
        )
        .unwrap();
        let transport = spawn_stdio(&binary, directory.path()).unwrap();
        let pid = transport.child.id().expect("child pid");
        drop(transport);
        // `kill_on_drop(true)` must terminate the child instead of orphaning it.
        let mut gone = false;
        for _ in 0..100 {
            let alive = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
            if !alive {
                gone = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(gone, "dropping the transport left process {pid} running");
    }

    /// One oversized JSON-RPC reply line for `id`; the id precedes the giant
    /// result value so the reader can correlate it from a bounded prefix.
    fn oversized_json_reply(id: i64, min_payload_len: usize) -> Vec<u8> {
        let prefix = format!("{{\"id\":{id},\"result\":{{\"pad\":\"");
        let suffix = "\"}}";
        let mut line = prefix.into_bytes();
        line.resize(min_payload_len - suffix.len(), b'a');
        line.extend_from_slice(suffix.as_bytes());
        assert!(line.len() >= min_payload_len);
        line.push(b'\n');
        line
    }

    fn oversized_json_notification(min_payload_len: usize) -> Vec<u8> {
        let prefix = "{\"method\":\"x\",\"params\":{\"pad\":\"";
        let suffix = "\"}}";
        let mut line = prefix.as_bytes().to_vec();
        line.resize(min_payload_len - suffix.len(), b'a');
        line.extend_from_slice(suffix.as_bytes());
        assert!(line.len() >= min_payload_len);
        line.push(b'\n');
        line
    }

    #[tokio::test]
    async fn line_reader_isolates_an_oversized_reply_and_continues() {
        let mut input = oversized_json_reply(41, MAX_FRAME_BYTES + 1);
        input.extend_from_slice(b"{\"id\":42,\"result\":{\"ok\":true}}\n");
        let mut reader = LineReader::new(&input[..]);
        let first = reader
            .read()
            .await
            .expect("an oversized reply must be a per-request error, not a fatal transport error")
            .expect("the synthetic per-request error");
        assert_eq!(first["id"], 41);
        assert_eq!(first["error"]["code"], -32000);
        assert_eq!(first["error"]["message"], "Codex reply exceeds frame limit");
        assert!(first.get("result").is_none());
        let second = reader
            .read()
            .await
            .expect("the reader must remain usable after draining the oversized reply")
            .expect("following reply");
        assert_eq!(second["id"], 42);
        assert!(reader.read().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn line_reader_discards_an_oversized_notification_and_continues() {
        let mut input = oversized_json_notification(MAX_FRAME_BYTES + 1);
        input.extend_from_slice(b"{\"id\":7,\"result\":{\"ok\":true}}\n");
        let mut reader = LineReader::new(&input[..]);
        let next = reader
            .read()
            .await
            .expect("an oversized notification must be discarded, not kill the reader")
            .expect("following reply");
        assert_eq!(next["id"], 7);
        assert_eq!(next["result"]["ok"], true);
        assert!(reader.read().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn oversized_stdio_reply_fails_only_that_request_and_keeps_rpc_alive() {
        use crate::rpc::RpcClient;
        use tokio::io::{ReadHalf, WriteHalf};

        struct DuplexWriter(WriteHalf<tokio::io::DuplexStream>);

        #[async_trait]
        impl JsonWriter for DuplexWriter {
            async fn write(&mut self, value: Value) -> Result<(), TransportError> {
                let mut line = serde_json::to_vec(&value)
                    .map_err(|error| TransportError::Protocol(error.to_string()))?;
                line.push(b'\n');
                self.0.write_all(&line).await?;
                self.0.flush().await?;
                Ok(())
            }

            async fn close(&mut self) {}
        }

        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client);
        let (server_reader, mut server_writer) = tokio::io::split(server);

        let responder = tokio::spawn(async move {
            let mut lines = BufReader::new(server_reader);
            let mut ids = Vec::new();
            for _ in 0..2 {
                let frame = read_line(&mut lines, 4096)
                    .await
                    .unwrap()
                    .expect("one request frame");
                let value: Value =
                    serde_json::from_slice(frame.strip_suffix(&b"\n"[..]).unwrap()).unwrap();
                ids.push(value["id"].clone());
            }
            let oversized = oversized_json_reply(
                ids[0].as_i64().expect("numeric request id"),
                MAX_FRAME_BYTES + 1,
            );
            server_writer.write_all(&oversized).await.unwrap();
            server_writer
                .write_all(format!("{{\"id\":{},\"result\":{{\"ok\":true}}}}\n", ids[1]).as_bytes())
                .await
                .unwrap();
            server_writer.flush().await.unwrap();
            // Keep the peer halves open until the caller has asserted liveness.
            (lines, server_writer)
        });

        let reader: ReadHalf<tokio::io::DuplexStream> = client_reader;
        let (rpc, _requests) = RpcClient::start(
            Box::new(DuplexWriter(client_writer)),
            Box::new(LineReader::new(reader)),
            std::time::Duration::from_secs(5),
        );
        let (first, second) = tokio::join!(
            rpc.request("thread/fork", serde_json::json!({})),
            rpc.request("ping", serde_json::json!({})),
        );
        assert!(
            rpc.is_alive(),
            "one oversized reply must not tear down the RPC connection"
        );
        let first = first.expect(
            "the oversized reply must reach its caller as a per-request RPC error, not a transport failure",
        );
        let error = first.expect_err("an oversized reply is an error for that request");
        assert_eq!(error.code, -32000);
        assert_eq!(error.message, "Codex reply exceeds frame limit");
        let second = second
            .expect("the following request must still resolve")
            .expect("the following request's reply succeeds");
        assert_eq!(second, serde_json::json!({"ok": true}));
        assert!(rpc.is_alive());
        let _keep_peer_open = responder.await.unwrap();
    }
}
