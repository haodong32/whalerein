//! One bounded NDJSON transport for requests and notifications.

use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, watch};
use whalerein_adapter_jsonrpc::{
    read_line, FrameError, PendingRequests, RegisterError, RequestIds,
};
use whalerein_hub::{AdapterError, RejectCode};

use crate::protocol::{Initialize, Notification, RpcError, MAX_FRAME_BYTES, PROTOCOL_VERSION};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const MAX_REQUESTS: usize = 32;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RpcFailure {
    #[error("App Server connection is closed")]
    Closed,
    #[error("App Server installation needs repair or a restart")]
    Blocked,
    #[error("App Server request timed out")]
    Timeout,
    #[error("App Server request exceeds the frame limit")]
    FrameLimit,
    #[error("App Server is handling too many requests")]
    Busy,
    #[error("App Server rejected the request ({code})", code = .0.code)]
    Remote(RpcError),
}

impl From<RpcFailure> for AdapterError {
    fn from(error: RpcFailure) -> Self {
        match &error {
            // Read, observe and control calls share this conversion. The App
            // Server's application-level rejections are definite outcomes and
            // keep the same classification `command_error` gives commands, so
            // Hub can answer with the matching wire code instead of treating a
            // deterministic refusal as an uncertain protocol failure.
            RpcFailure::Remote(remote) => match remote.code {
                -32001 | -32601 => Self::Unsupported,
                -32002 => Self::Rejected(RejectCode::NotFound),
                -32003 => Self::Rejected(RejectCode::Conflict),
                -32004 => Self::Rejected(RejectCode::Expired),
                -32005 | -32010 => Self::Rejected(RejectCode::StaleTarget),
                -32011 => Self::Rejected(RejectCode::ProtocolMismatch),
                -32013 => Self::Rejected(RejectCode::Busy),
                -32600 | -32602 => Self::Rejected(RejectCode::InvalidRequest),
                -32014 => Self::Unauthorized,
                -32015 => Self::ResponseTooLarge,
                -32016 => Self::CreateWorkspaceNotFound,
                -32017 => Self::CreatePresetNotFound,
                // Codes that may follow a native mutation, or that name no
                // definite native rejection, stay uncertain for non-command
                // callers as well.
                _ => Self::Protocol(error.to_string()),
            },
            RpcFailure::FrameLimit => Self::Protocol(error.to_string()),
            RpcFailure::Blocked => Self::AttachmentRejected(error.to_string()),
            _ => Self::Transport(error.to_string()),
        }
    }
}

type Response = Result<Value, RpcError>;

struct Shared {
    pending: PendingRequests<u64, Response>,
    notifications: broadcast::Sender<Notification>,
    closed: watch::Sender<bool>,
}

impl Shared {
    fn close(&self) {
        self.pending.close();
        self.closed.send_replace(true);
    }

    fn dispatch(&self, value: Value) -> Option<()> {
        let object = value.as_object()?;
        if object.get("jsonrpc")?.as_str()? != "2.0" {
            return None;
        }
        if let Some(method) = object.get("method") {
            if object.contains_key("id") {
                return None;
            }
            let method = method.as_str()?.to_owned();
            // `params: null` and an absent member both mean "no parameters";
            // only a non-object value is a malformed notification.
            let params = match object.get("params") {
                None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
                Some(params) if params.is_object() => params.clone(),
                Some(_) => return None,
            };
            let _ = self.notifications.send(Notification { method, params });
            return Some(());
        }
        let id = object.get("id")?.as_u64()?;
        // JSON `null` is absence: a serializer that emits `"error": null` for an
        // unset member must not turn a successful reply into a dropped frame
        // (which would leave the caller waiting for a reply already delivered).
        // `result: null` remains a valid successful result.
        let response = match (
            object.get("result"),
            object.get("error").filter(|error| !error.is_null()),
        ) {
            (Some(result), None) => Ok(result.clone()),
            (None, Some(error)) => Err(serde_json::from_value(error.clone()).ok()?),
            _ => return None,
        };
        self.pending.complete(&id, response);
        Some(())
    }
}

pub(crate) struct Transport {
    ids: RequestIds,
    outbound: mpsc::Sender<Vec<u8>>,
    shared: Arc<Shared>,
    permitted: OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.shared.close();
    }
}

impl Transport {
    pub(crate) async fn initialize(
        io: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    ) -> Result<(Arc<Self>, Initialize), AdapterError> {
        let rpc = Arc::new(Self::start(io));
        let result = rpc
            .request_with_timeout(
                "initialize",
                json!({
                    "protocol_version": PROTOCOL_VERSION,
                    "client": {"name": "WhaleRein Hub", "version": env!("CARGO_PKG_VERSION")},
                }),
                HANDSHAKE_TIMEOUT,
            )
            .await?;
        let hello: Initialize = serde_json::from_value(result)
            .map_err(|_| AdapterError::Protocol("invalid App Server handshake".into()))?;
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(AdapterError::Protocol(
                "App Server protocol mismatch".into(),
            ));
        }
        Ok((rpc, hello))
    }

    fn start(io: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Self {
        let (reader, writer) = tokio::io::split(io);
        let (outbound, receiver) = mpsc::channel(MAX_REQUESTS);
        let (notifications, _) = broadcast::channel(256);
        let (closed, _) = watch::channel(false);
        let shared = Arc::new(Shared {
            pending: PendingRequests::new(MAX_REQUESTS),
            notifications,
            closed,
        });
        tokio::spawn(read_loop(BufReader::new(reader), Arc::clone(&shared)));
        tokio::spawn(write_loop(writer, receiver, Arc::clone(&shared)));
        Self {
            ids: RequestIds::default(),
            outbound,
            shared,
            permitted: OnceLock::new(),
        }
    }

    pub(crate) fn fence_installation(&self, permitted: impl Fn() -> bool + Send + Sync + 'static) {
        let result = self.permitted.set(Box::new(permitted));
        debug_assert!(result.is_ok());
    }

    pub(crate) fn close(&self) {
        self.shared.close();
    }

    pub(crate) fn is_closed(&self) -> bool {
        *self.shared.closed.borrow()
    }

    pub(crate) fn start_heartbeat(self: &Arc<Self>, incarnation: String) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(HEARTBEAT_INTERVAL).await;
                let Some(rpc) = weak.upgrade() else { break };
                if !rpc.ping(&incarnation).await {
                    break;
                }
            }
        });
    }

    pub(crate) async fn ping(&self, incarnation: &str) -> bool {
        let result = self
            .request_with_timeout("ping", json!({}), HANDSHAKE_TIMEOUT)
            .await;
        let alive = result.is_ok_and(|value| {
            value["ok"] == true && value["incarnation_id"].as_str() == Some(incarnation)
        });
        if !alive {
            self.shared.close();
        }
        alive
    }

    pub(crate) fn notifications(&self) -> broadcast::Receiver<Notification> {
        self.shared.notifications.subscribe()
    }

    pub(crate) fn closed(&self) -> watch::Receiver<bool> {
        self.shared.closed.subscribe()
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, RpcFailure> {
        self.request_with_timeout(method, params, REQUEST_TIMEOUT)
            .await
    }

    pub(crate) async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcFailure> {
        if self.permitted.get().is_some_and(|permitted| !permitted()) {
            self.close();
            return Err(RpcFailure::Blocked);
        }
        let id = self.ids.next();
        let mut frame = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        }))
        .expect("JSON values are serializable");
        if frame.len() > MAX_FRAME_BYTES {
            return Err(RpcFailure::FrameLimit);
        }
        frame.push(b'\n');

        let (_pending, receiver) =
            self.shared
                .pending
                .register(id)
                .map_err(|error| match error {
                    RegisterError::Closed => RpcFailure::Closed,
                    RegisterError::Busy => RpcFailure::Busy,
                })?;
        tokio::time::timeout(timeout, async {
            self.outbound
                .send(frame)
                .await
                .map_err(|_| RpcFailure::Closed)?;
            receiver
                .await
                .map_err(|_| RpcFailure::Closed)?
                .map_err(RpcFailure::Remote)
        })
        .await
        .map_err(|_| RpcFailure::Timeout)?
    }
}

async fn read_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<Value>> {
    let invalid_length = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid App Server frame length",
        )
    };
    loop {
        let Some(mut bytes) = read_line(reader, MAX_FRAME_BYTES + 1)
            .await
            .map_err(|error| match error {
                FrameError::Io(error) => error,
                FrameError::TooLarge => invalid_length(),
            })?
        else {
            return Ok(None);
        };
        if bytes.pop() != Some(b'\n') {
            return Err(invalid_length());
        }
        // A blank or whitespace-only line carries no frame. `None` means the
        // stream closed, so this must skip, not fail the connection.
        if bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        return serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other);
    }
}

async fn read_loop(mut reader: BufReader<impl AsyncRead + Unpin>, shared: Arc<Shared>) {
    let mut closed = shared.closed.subscribe();
    loop {
        let frame = tokio::select! {
            _ = closed.wait_for(|closed| *closed) => break,
            frame = read_frame(&mut reader) => frame,
        };
        let Ok(Some(value)) = frame else { break };
        if shared.dispatch(value).is_none() {
            break;
        }
    }
    shared.close();
}

async fn write_loop(
    mut writer: impl AsyncWrite + Unpin,
    mut receiver: mpsc::Receiver<Vec<u8>>,
    shared: Arc<Shared>,
) {
    let mut closed = shared.closed.subscribe();
    loop {
        let frame = tokio::select! {
            _ = closed.wait_for(|closed| *closed) => break,
            frame = receiver.recv() => frame,
        };
        let Some(frame) = frame else { break };
        let written = tokio::select! {
            _ = closed.wait_for(|closed| *closed) => break,
            result = writer.write_all(&frame) => result,
        };
        if written.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
    shared.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn request_frame(reader: &mut BufReader<impl AsyncRead + Unpin>) -> Value {
        read_frame(reader).await.unwrap().unwrap()
    }

    async fn send_frame(writer: &mut (impl AsyncWrite + Unpin), value: Value) {
        let mut frame = serde_json::to_vec(&value).unwrap();
        frame.push(b'\n');
        writer.write_all(&frame).await.unwrap();
    }

    #[tokio::test]
    async fn bulk_rpc_transfers_oversized_native_parameters_and_results() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let (client, peer) = tokio::io::duplex(64 * 1024);
        let transport = Arc::new(Transport::start(client));
        let (reader, mut writer) = tokio::io::split(peer);
        let mut reader = BufReader::new(reader);

        let size = 5 * 1024 * 1024;
        let expected = "x".repeat(size);
        let payload = serde_json::to_vec(&json!({ "text": &expected })).unwrap();
        let responder = tokio::spawn(async move {
            let mut upload = Vec::new();
            loop {
                let request = request_frame(&mut reader).await;
                let params = &request["params"];
                let result = match request["method"].as_str().unwrap() {
                    "bulk.open" => {
                        assert_eq!(params["method"], "queue.update");
                        assert_eq!(params["size"], payload.len());
                        json!({ "id": "upload" })
                    }
                    "bulk.write" => {
                        assert_eq!(params["id"], "upload");
                        assert_eq!(params["offset"], upload.len());
                        upload.extend(STANDARD.decode(params["data"].as_str().unwrap()).unwrap());
                        json!({ "offset": upload.len() })
                    }
                    "bulk.exec" if params["id"] == "upload" => {
                        assert_eq!(upload, payload);
                        json!({ "id": "download", "size": payload.len() })
                    }
                    "bulk.exec" => json!({ "result": { "available": true } }),
                    "bulk.read" => {
                        assert_eq!(params["id"], "download");
                        let start = params["offset"].as_u64().unwrap() as usize;
                        let end = (start + 2 * 1024 * 1024).min(payload.len());
                        json!({ "data": STANDARD.encode(&payload[start..end]) })
                    }
                    "bulk.close" => {
                        assert_eq!(params["id"], "download");
                        return;
                    }
                    other => panic!("unexpected bulk method {other}"),
                };
                send_frame(
                    &mut writer,
                    json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }),
                )
                .await;
            }
        });
        assert_eq!(
            crate::bulk::request(&transport, "queue.read", json!({ "session_id": "session" }))
                .await
                .unwrap(),
            json!({ "available": true }),
        );
        let result = crate::bulk::request(&transport, "queue.update", json!({ "text": &expected }))
            .await
            .unwrap();
        assert_eq!(result["text"], expected);
        responder.await.unwrap();
    }

    #[tokio::test]
    async fn correlates_out_of_order_replies_and_drops_cancelled_requests() {
        let (client, peer) = tokio::io::duplex(1024);
        let rpc = Arc::new(Transport::start(client));
        let (reader, mut writer) = tokio::io::split(peer);
        let mut reader = BufReader::new(reader);
        let one = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.request("one", json!({})).await }
        });
        let first = request_frame(&mut reader).await;
        let cancelled = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.request("cancelled", json!({})).await }
        });
        let intermediate = request_frame(&mut reader).await;
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        let last = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.request("last", json!({})).await }
        });
        let second = request_frame(&mut reader).await;
        for (frame, result) in [
            (second, "last"),
            (intermediate, "cancelled"),
            (first, "one"),
        ] {
            send_frame(
                &mut writer,
                json!({"jsonrpc":"2.0", "id":frame["id"], "result":result}),
            )
            .await;
        }
        assert_eq!(one.await.unwrap().unwrap(), "one");
        assert_eq!(last.await.unwrap().unwrap(), "last");
        assert!(rpc.shared.pending.is_empty());
    }

    #[tokio::test]
    async fn rejects_oversized_outbound_and_expires_unanswered_requests() {
        let (client, _peer) = tokio::io::duplex(1024);
        let rpc = Transport::start(client);
        let result = rpc
            .request("oversize", json!({"value": "x".repeat(MAX_FRAME_BYTES)}))
            .await;
        assert!(matches!(result, Err(RpcFailure::FrameLimit)));
        let result = rpc
            .request_with_timeout("unanswered", json!({}), Duration::from_millis(1))
            .await;
        assert!(matches!(result, Err(RpcFailure::Timeout)));
        assert!(rpc.shared.pending.is_empty());
        rpc.close();
        assert!(matches!(
            rpc.request("closed", json!({})).await,
            Err(RpcFailure::Closed)
        ));
    }

    #[tokio::test]
    async fn null_error_member_does_not_drop_a_successful_reply() {
        let (client, peer) = tokio::io::duplex(1024);
        let rpc = Arc::new(Transport::start(client));
        let (reader, mut writer) = tokio::io::split(peer);
        let mut reader = BufReader::new(reader);
        let pending = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move {
                rpc.request_with_timeout("ok", json!({}), Duration::from_millis(1_500))
                    .await
            }
        });
        let frame = request_frame(&mut reader).await;
        // A serializer that emits `"error": null` for an unset error member must
        // not make a successful reply look malformed.
        send_frame(
            &mut writer,
            json!({
                "jsonrpc": "2.0",
                "id": frame["id"],
                "result": {"ok": true},
                "error": null
            }),
        )
        .await;
        assert_eq!(
            pending.await.unwrap().unwrap(),
            json!({"ok": true}),
            "a successful reply with a null error member must resolve the call"
        );
    }

    #[tokio::test]
    async fn null_params_notification_is_accepted() {
        let (client, peer) = tokio::io::duplex(1024);
        let rpc = Arc::new(Transport::start(client));
        let (_, mut writer) = tokio::io::split(peer);
        let mut notifications = rpc.notifications();
        send_frame(
            &mut writer,
            json!({"jsonrpc": "2.0", "method": "session.event", "params": null}),
        )
        .await;
        let notification = tokio::time::timeout(Duration::from_millis(1_500), notifications.recv())
            .await
            .expect("notification with null params must be delivered")
            .expect("notification channel stays open");
        assert_eq!(notification.method, "session.event");
    }

    /// A blank or whitespace-only NDJSON frame is noise between JSON-RPC
    /// frames, not end of stream. Treating it as a malformed frame closed the
    /// connection and failed every pending request even though the reply
    /// followed immediately.
    #[tokio::test]
    async fn blank_and_whitespace_frames_are_skipped() {
        let (client, peer) = tokio::io::duplex(1024);
        let rpc = Arc::new(Transport::start(client));
        let (reader, mut writer) = tokio::io::split(peer);
        let mut reader = BufReader::new(reader);
        let pending = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move {
                rpc.request_with_timeout("ping", json!({}), Duration::from_millis(1_500))
                    .await
            }
        });
        let frame = request_frame(&mut reader).await;
        writer.write_all(b"\n \t \n").await.unwrap();
        send_frame(
            &mut writer,
            json!({"jsonrpc": "2.0", "id": frame["id"], "result": {"ok": true}}),
        )
        .await;
        assert_eq!(
            pending.await.unwrap().unwrap(),
            json!({"ok": true}),
            "blank and whitespace frames must be skipped without closing the connection"
        );
        assert!(!*rpc.closed().borrow());
    }

    #[tokio::test]
    async fn invalid_envelopes_fail_closed_with_all_pending_requests() {
        let cases = [
            json!(null),
            json!({"jsonrpc":"1.0","id":1,"result":null}),
            json!({"jsonrpc":"2.0","method":"session.event","id":1,"params":{}}),
            json!({"jsonrpc":"2.0","method":"session.event","params":[]}),
            json!({"jsonrpc":"2.0","id":"1","result":null}),
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32601},"result":null}),
        ];
        for value in cases {
            let (client, peer) = tokio::io::duplex(1024);
            let rpc = Arc::new(Transport::start(client));
            let (reader, mut writer) = tokio::io::split(peer);
            let mut reader = BufReader::new(reader);
            let pending = tokio::spawn({
                let rpc = Arc::clone(&rpc);
                async move { rpc.request("pending", json!({})).await }
            });
            let _ = request_frame(&mut reader).await;
            send_frame(&mut writer, value).await;
            assert!(matches!(pending.await.unwrap(), Err(RpcFailure::Closed)));
            assert!(*rpc.closed().borrow());
        }
    }
}
