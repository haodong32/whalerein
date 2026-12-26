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
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{ChildStderr, ChildStdin};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{client_async, WebSocketStream};
use whalerein_adapter_jsonrpc::{read_line, FrameError};

/// Refuse frames larger than this instead of growing without bound.
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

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
            // `read_line` counts the framing newline in its bound. The 16 MiB
            // limit is inclusive payload bytes, matching the WebSocket
            // transport.
            let Some(mut bytes) = read_line(&mut self.lines, MAX_FRAME_BYTES + 1)
                .await
                .map_err(|error| match error {
                    FrameError::Io(error) => TransportError::from(error),
                    FrameError::TooLarge => TransportError::Protocol("frame exceeds limit".into()),
                })?
            else {
                return Ok(None);
            };
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            if bytes.len() > MAX_FRAME_BYTES {
                return Err(TransportError::Protocol("frame exceeds limit".into()));
            }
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

pub(crate) struct StdioTransport {
    pub parts: TransportParts,
    pub child: tokio::process::Child,
}

/// Spawn `codex app-server --listen stdio://` and expose its stdio as a
/// transport. `data_root` becomes `CODEX_HOME`, keeping the store private.
pub(crate) fn spawn_stdio(
    binary: &Path,
    data_root: &Path,
) -> Result<StdioTransport, TransportError> {
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("app-server")
        .arg("--listen")
        .arg("stdio://")
        .env("CODEX_HOME", data_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    detach_tokio(&mut command);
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
                "error": {"code": -32000, "message": "Codex reply exceeds frame limit"}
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

// ---------------------------------------------------------------------------
// Managed process launch.
// ---------------------------------------------------------------------------

/// Create a detached `codex app-server --listen unix://PATH` process whose
/// lifetime is independent of the Hub. The caller keeps the handle until the
/// handshake proves the endpoint belongs to this data root, then disarms it.
pub(crate) fn spawn_unix_app_server(
    binary: &Path,
    socket: &Path,
    data_root: &Path,
    log_file: &Path,
) -> Result<std::process::Child, TransportError> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
        .ok()
        .map(Stdio::from)
        .unwrap_or_else(Stdio::null);
    let mut command = std::process::Command::new(binary);
    command
        .arg("app-server")
        .arg("--listen")
        .arg(format!("unix://{}", socket.display()))
        .env("CODEX_HOME", data_root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    detach(&mut command);
    command
        .spawn()
        .map_err(|error| TransportError::Io(error.to_string()))
}

#[cfg(unix)]
fn detach(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // Put the managed server in its own session so it survives Hub exit and
    // updater replacement. `pre_exec` runs after fork and before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn detach(_command: &mut std::process::Command) {}

#[cfg(unix)]
fn detach_tokio(command: &mut tokio::process::Command) {
    use std::os::unix::process::CommandExt;
    let standard = command.as_std_mut();
    unsafe {
        standard.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn detach_tokio(_command: &mut tokio::process::Command) {}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn unix_app_server_spawn_uses_the_log_file_when_available() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("fake-codex");
        std::fs::write(&binary, b"#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let socket = directory.path().join("server.sock");
        let log = directory.path().join("server.log");

        let mut child = spawn_unix_app_server(&binary, &socket, directory.path(), &log).unwrap();
        let _ = child.kill();
        let _ = child.wait();

        // A log path whose parent cannot be created falls back to a null sink.
        let unavailable = directory.path().join("missing").join("server.log");
        let mut child =
            spawn_unix_app_server(&binary, &socket, directory.path(), &unavailable).unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
}
