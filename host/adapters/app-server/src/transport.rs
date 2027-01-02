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
/// Bound for a health probe issued during registry reconciliation. It stays
/// below Hub's 2 s live-probe deadline so a probe queued behind saturated
/// traffic resolves as inconclusive before the caller times it out and drops
/// a healthy connection.
pub(crate) const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(1_000);
pub(crate) const MAX_REQUESTS: usize = 32;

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

/// Outcome of a heartbeat or health `ping` probe.
///
/// Saturation is backpressure, not evidence that the App Server process died:
/// RFC v1 section 4.3 answers excess in-flight work with `-32013 limit_exceeded`
/// and keeps the connection alive, and this transport's own 32-slot table
/// rejects excess calls locally with [`RpcFailure::Busy`]. Only [`Dead`] is
/// allowed to close the transport so a busy but healthy connection keeps its
/// in-flight requests.
///
/// [`Dead`]: PingOutcome::Dead
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PingOutcome {
    /// The peer answered with `ok: true` and the expected incarnation.
    Alive,
    /// The probe could not prove liveness because the transport or peer is
    /// saturated. The connection stays open and the caller should retry later.
    Inconclusive,
    /// The peer closed, failed, or answered inconsistently. The transport is
    /// closed.
    Dead,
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

    pub(crate) fn start(io: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Self {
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
        let mut closed = self.closed();
        tokio::spawn(async move {
            loop {
                // Stop promptly when the transport closes or is dropped
                // instead of lingering until the next heartbeat interval.
                tokio::select! {
                    _ = closed.wait_for(|closed| *closed) => break,
                    _ = tokio::time::sleep(HEARTBEAT_INTERVAL) => {}
                }
                let Some(rpc) = weak.upgrade() else { break };
                match rpc.probe(&incarnation).await {
                    // A Busy or saturated probe is backpressure: retry on the
                    // next heartbeat interval without closing the transport.
                    PingOutcome::Alive | PingOutcome::Inconclusive => {}
                    PingOutcome::Dead => break,
                }
            }
        });
    }

    /// Reports definite liveness only, using the bounded health-probe timeout.
    /// A saturated or inconclusive probe returns `false` without closing the
    /// transport; only a proven-dead peer closes it. Callers that must
    /// distinguish backpressure from death can use [`Self::probe`].
    pub(crate) async fn ping(&self, incarnation: &str) -> bool {
        self.probe_health(incarnation).await == PingOutcome::Alive
    }

    /// Probes liveness, closing the transport only when death is proven.
    pub(crate) async fn probe(&self, incarnation: &str) -> PingOutcome {
        self.probe_with_timeout(incarnation, HANDSHAKE_TIMEOUT)
            .await
    }

    /// Bounded liveness probe for registry reconciliation. A probe queued
    /// behind outstanding requests times out as inconclusive before Hub's live
    /// probe deadline instead of letting the caller treat saturation as death.
    pub(crate) async fn probe_health(&self, incarnation: &str) -> PingOutcome {
        self.probe_with_timeout(incarnation, HEALTH_PROBE_TIMEOUT)
            .await
    }

    async fn probe_with_timeout(&self, incarnation: &str, timeout: Duration) -> PingOutcome {
        let result = self.request_with_timeout("ping", json!({}), timeout).await;
        let outcome = match result {
            Ok(value) => {
                if value["ok"] == true && value["incarnation_id"].as_str() == Some(incarnation) {
                    PingOutcome::Alive
                } else {
                    PingOutcome::Dead
                }
            }
            // All local request slots are occupied right now. The wait is
            // bounded by the outstanding requests' own timeouts and the next
            // heartbeat tick; sending more probes would grow pending work.
            Err(RpcFailure::Busy) => PingOutcome::Inconclusive,
            // The peer's own in-flight cap. RFC v1 section 4.3 requires the
            // connection to survive `-32013 limit_exceeded`.
            Err(RpcFailure::Remote(remote)) if remote.code == -32013 => PingOutcome::Inconclusive,
            // A probe queued behind other in-flight requests may time out
            // without the peer being dead. Once the backlog drains, a lone
            // unanswered probe still fails closed below.
            Err(RpcFailure::Timeout) if !self.is_closed() && !self.shared.pending.is_empty() => {
                PingOutcome::Inconclusive
            }
            Err(_) => PingOutcome::Dead,
        };
        if outcome == PingOutcome::Dead {
            self.shared.close();
        }
        outcome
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;

    async fn request_frame(reader: &mut BufReader<impl AsyncRead + Unpin>) -> Value {
        read_frame(reader).await.unwrap().unwrap()
    }

    async fn send_frame(writer: &mut (impl AsyncWrite + Unpin), value: Value) {
        let mut frame = serde_json::to_vec(&value).unwrap();
        frame.push(b'\n');
        writer.write_all(&frame).await.unwrap();
    }

    #[derive(Clone, Copy)]
    enum PingMode {
        Reply,
        Hold,
        ErrorOnce(i64),
    }

    enum PeerCommand {
        Release,
        SetPingMode(PingMode, oneshot::Sender<()>),
        Stop,
    }

    /// Scripted App Server peer for transport liveness tests. Ordinary requests
    /// are read and held without a reply until [`Peer::release`]; ping frames
    /// follow the configured [`PingMode`].
    struct Peer {
        commands: mpsc::UnboundedSender<PeerCommand>,
        pings: Arc<AtomicUsize>,
        held: Arc<AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Peer {
        async fn start(
            peer: tokio::io::DuplexStream,
            incarnation: &'static str,
            ping_mode: PingMode,
        ) -> Self {
            let (reader, mut writer) = tokio::io::split(peer);
            let mut reader = BufReader::new(reader);
            let (commands, mut command_rx) = mpsc::unbounded_channel();
            let pings = Arc::new(AtomicUsize::new(0));
            let held = Arc::new(AtomicUsize::new(0));
            let task_pings = Arc::clone(&pings);
            let task_held = Arc::clone(&held);
            let task = tokio::spawn(async move {
                let mut mode = ping_mode;
                let mut held_frames: Vec<(Value, bool)> = Vec::new();
                loop {
                    tokio::select! {
                        command = command_rx.recv() => match command {
                            Some(PeerCommand::Release) => {
                                for (id, is_ping) in held_frames.drain(..) {
                                    let result = if is_ping {
                                        json!({"ok": true, "incarnation_id": incarnation})
                                    } else {
                                        json!("hold-reply")
                                    };
                                    send_frame(
                                        &mut writer,
                                        json!({"jsonrpc": "2.0", "id": id, "result": result}),
                                    )
                                    .await;
                                }
                                task_held.store(0, Ordering::SeqCst);
                            }
                            Some(PeerCommand::SetPingMode(next, ack)) => {
                                mode = next;
                                let _ = ack.send(());
                            }
                            Some(PeerCommand::Stop) | None => break,
                        },
                        frame = read_frame(&mut reader) => {
                            let Ok(Some(frame)) = frame else { break };
                            let method = frame["method"].as_str().unwrap_or_default().to_owned();
                            let id = frame["id"].clone();
                            if method == "ping" {
                                task_pings.fetch_add(1, Ordering::SeqCst);
                                match mode {
                                    PingMode::Reply => {
                                        send_frame(
                                            &mut writer,
                                            json!({"jsonrpc": "2.0", "id": id, "result": {
                                                "ok": true, "incarnation_id": incarnation,
                                            }}),
                                        )
                                        .await;
                                    }
                                    PingMode::ErrorOnce(code) => {
                                        mode = PingMode::Reply;
                                        send_frame(
                                            &mut writer,
                                            json!({"jsonrpc": "2.0", "id": id, "error": {
                                                "code": code, "message": "busy",
                                            }}),
                                        )
                                        .await;
                                    }
                                    PingMode::Hold => {
                                        held_frames.push((id, true));
                                        task_held.fetch_add(1, Ordering::SeqCst);
                                    }
                                }
                            } else {
                                held_frames.push((id, false));
                                task_held.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                }
            });
            Self {
                commands,
                pings,
                held,
                task,
            }
        }

        fn pings(&self) -> usize {
            self.pings.load(Ordering::SeqCst)
        }

        fn held_count(&self) -> usize {
            self.held.load(Ordering::SeqCst)
        }

        fn release(&self) {
            let _ = self.commands.send(PeerCommand::Release);
        }

        async fn set_ping_mode(&self, mode: PingMode) {
            let (ack, done) = oneshot::channel();
            let _ = self.commands.send(PeerCommand::SetPingMode(mode, ack));
            let _ = done.await;
        }

        async fn stop(self) {
            let _ = self.commands.send(PeerCommand::Stop);
            let _ = self.task.await;
        }
    }

    async fn settle() {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
    }

    async fn settle_until(mut condition: impl FnMut() -> bool) {
        for _ in 0..20_000 {
            if condition() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("condition did not become true");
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

    /// Filling all 32 in-flight slots is backpressure, not connection death.
    /// The heartbeat/health ping must not close a healthy saturated transport
    /// or fail the requests already in flight; once slots drain it recovers.
    #[tokio::test]
    async fn saturated_ping_is_inconclusive_and_recovers_after_drain() {
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::Reply).await;
        let mut requests = Vec::new();
        for index in 0..MAX_REQUESTS {
            let rpc = Arc::clone(&rpc);
            requests.push(tokio::spawn(async move {
                rpc.request_with_timeout("hold", json!({"index": index}), Duration::from_secs(30))
                    .await
            }));
        }
        settle_until(|| peer.held_count() == MAX_REQUESTS).await;
        assert!(!rpc.is_closed());
        // One more request is definite local backpressure and must not close.
        assert!(matches!(
            rpc.request_with_timeout("hold", json!({}), Duration::from_secs(1))
                .await,
            Err(RpcFailure::Busy)
        ));
        assert!(!rpc.is_closed());

        // A probe at the cap is inconclusive: neither liveness nor death.
        assert!(!rpc.ping("incarnation-1").await);
        assert!(
            !rpc.is_closed(),
            "a Busy ping must not close a healthy saturated connection"
        );
        assert!(!*rpc.closed().borrow());
        assert_eq!(peer.pings(), 0, "a full request table rejects the probe");
        assert_eq!(peer.held_count(), MAX_REQUESTS);
        assert!(
            requests.iter().all(|request| !request.is_finished()),
            "in-flight requests must stay pending instead of failing closed"
        );

        // Saturation clears: every held request is answered and a real ping
        // proves the connection was healthy the whole time.
        peer.release();
        settle_until(|| requests.iter().all(tokio::task::JoinHandle::is_finished)).await;
        for request in requests {
            assert_eq!(request.await.unwrap().unwrap(), json!("hold-reply"));
        }
        assert!(
            rpc.ping("incarnation-1").await,
            "ping must succeed once the saturation drains"
        );
        assert!(!rpc.is_closed());
        peer.stop().await;
    }

    /// The server's own in-flight cap answers `-32013 limit_exceeded`; RFC v1
    /// section 4.3 says that is backpressure without tearing down the
    /// connection. A ping rejected with limit_exceeded must stay inconclusive.
    #[tokio::test]
    async fn server_limit_exceeded_ping_is_inconclusive_and_does_not_close() {
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::ErrorOnce(-32013)).await;

        assert!(!rpc.ping("incarnation-1").await);
        assert!(
            !rpc.is_closed(),
            "-32013 limit_exceeded is backpressure, not connection death"
        );
        assert!(!*rpc.closed().borrow());
        assert!(
            rpc.ping("incarnation-1").await,
            "the next ping proves liveness once the peer accepts it"
        );
        assert!(!rpc.is_closed());
        peer.stop().await;
    }

    /// A probe that times out while other requests are still outstanding is
    /// queued behind saturation, not proof the peer died; closing here would
    /// fail all in-flight requests. With no other work, a lone unanswered
    /// probe still fails closed (see the companion test).
    #[tokio::test(start_paused = true)]
    async fn ping_timeout_while_other_requests_are_pending_is_inconclusive() {
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::Hold).await;
        let hold = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move {
                rpc.request_with_timeout("hold", json!({}), Duration::from_secs(30))
                    .await
            }
        });
        settle_until(|| peer.held_count() == 1).await;
        let ping = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.ping("incarnation-1").await }
        });
        settle_until(|| peer.pings() == 1).await;
        tokio::time::advance(HANDSHAKE_TIMEOUT + Duration::from_millis(1)).await;
        settle_until(|| ping.is_finished()).await;
        assert!(!ping.await.unwrap());
        assert!(
            !rpc.is_closed(),
            "an unanswered probe while at least one request is still in flight is inconclusive"
        );
        assert!(
            !hold.is_finished(),
            "the pending request must survive the probe"
        );

        peer.release();
        settle_until(|| hold.is_finished()).await;
        assert_eq!(hold.await.unwrap().unwrap(), json!("hold-reply"));
        peer.set_ping_mode(PingMode::Reply).await;
        assert!(rpc.ping("incarnation-1").await);
        assert!(!rpc.is_closed());
        peer.stop().await;
    }

    /// Registry reconciliation calls the shorter health probe. Even when the
    /// probe is queued behind other outstanding work and cannot be answered
    /// within its own bound, it must resolve as inconclusive before Hub's
    /// live-probe deadline rather than closing the connection.
    #[tokio::test(start_paused = true)]
    async fn health_probe_timeout_behind_pending_work_is_inconclusive() {
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::Hold).await;
        let hold = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move {
                rpc.request_with_timeout("hold", json!({}), Duration::from_secs(30))
                    .await
            }
        });
        settle_until(|| peer.held_count() == 1).await;
        let probe = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.probe_health("incarnation-1").await }
        });
        settle_until(|| peer.pings() == 1).await;
        tokio::time::advance(HEALTH_PROBE_TIMEOUT + Duration::from_millis(1)).await;
        settle_until(|| probe.is_finished()).await;
        assert_eq!(probe.await.unwrap(), PingOutcome::Inconclusive);
        assert!(!rpc.is_closed());
        assert!(!hold.is_finished());
        peer.release();
        settle_until(|| hold.is_finished()).await;
        assert_eq!(hold.await.unwrap().unwrap(), json!("hold-reply"));
        peer.stop().await;
    }

    /// A genuinely unresponsive peer with no in-flight work must still be
    /// declared dead when its lone liveness probe times out.
    #[tokio::test(start_paused = true)]
    async fn ping_timeout_without_other_pending_work_fails_closed() {
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::Hold).await;
        let ping = tokio::spawn({
            let rpc = Arc::clone(&rpc);
            async move { rpc.ping("incarnation-1").await }
        });
        settle_until(|| peer.pings() == 1).await;
        tokio::time::advance(HANDSHAKE_TIMEOUT + Duration::from_millis(1)).await;
        settle_until(|| ping.is_finished()).await;
        assert!(!ping.await.unwrap());
        assert!(
            rpc.is_closed(),
            "an unanswered lone liveness probe must close a hung peer"
        );
        peer.stop().await;
    }

    #[tokio::test]
    async fn ping_rejects_mismatched_incarnation_and_closes() {
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "other-incarnation", PingMode::Reply).await;
        assert!(!rpc.ping("incarnation-1").await);
        assert!(rpc.is_closed(), "a matching incarnation is required");
        peer.stop().await;
    }

    #[tokio::test]
    async fn peer_disconnect_closes_transport_and_ping_reports_dead() {
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::Reply).await;
        peer.stop().await;
        settle_until(|| rpc.is_closed()).await;
        assert!(!rpc.ping("incarnation-1").await);
        assert!(rpc.is_closed());
    }

    /// The heartbeat loop must treat a saturated probe as inconclusive
    /// (retrying on later ticks without closing), resume real pings once the
    /// backlog drains, and leave no task behind when the transport goes away.
    #[tokio::test(start_paused = true)]
    async fn heartbeat_keeps_saturated_connection_open_and_recovers_without_leaking_tasks() {
        let runtime = tokio::runtime::Handle::current();
        let baseline = runtime.metrics().num_alive_tasks();
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::Reply).await;
        let mut holds = Vec::new();
        for index in 0..MAX_REQUESTS {
            let rpc = Arc::clone(&rpc);
            holds.push(tokio::spawn(async move {
                rpc.request_with_timeout("hold", json!({"index": index}), Duration::from_secs(30))
                    .await
            }));
        }
        settle_until(|| peer.held_count() == MAX_REQUESTS).await;
        rpc.start_heartbeat("incarnation-1".into());
        settle().await;

        // Two heartbeat ticks while every slot is occupied: each probe is
        // inconclusive and backed off until the next interval. Nothing is
        // closed, failed, or queued behind the outstanding requests.
        for _ in 0..2 {
            tokio::time::advance(HEARTBEAT_INTERVAL + Duration::from_millis(1)).await;
            settle().await;
            assert!(
                !rpc.is_closed(),
                "a heartbeat tick at saturation must not close the connection"
            );
            assert_eq!(peer.pings(), 0, "a saturated probe is rejected locally");
            assert_eq!(
                peer.held_count(),
                MAX_REQUESTS,
                "inconclusive probes must not queue extra frames"
            );
            assert!(
                holds.iter().all(|hold| !hold.is_finished()),
                "in-flight work must not fail while the heartbeat backs off"
            );
        }

        peer.release();
        settle_until(|| holds.iter().all(tokio::task::JoinHandle::is_finished)).await;
        for hold in holds {
            assert_eq!(hold.await.unwrap().unwrap(), json!("hold-reply"));
        }
        assert!(!rpc.is_closed());

        // The next tick after saturation clears sends a real ping, proving
        // the heartbeat task kept running through the inconclusive ticks.
        tokio::time::advance(HEARTBEAT_INTERVAL + Duration::from_millis(1)).await;
        settle_until(|| peer.pings() >= 1).await;
        settle().await;
        assert_eq!(peer.pings(), 1);
        assert!(!rpc.is_closed());

        // Dropping the transport closes the loops and the heartbeat exits on
        // its own; the peer is the only extra task left.
        drop(rpc);
        tokio::time::advance(HEARTBEAT_INTERVAL + Duration::from_millis(1)).await;
        settle_until(|| runtime.metrics().num_alive_tasks() <= baseline + 1).await;
        peer.stop().await;
        settle_until(|| runtime.metrics().num_alive_tasks() == baseline).await;
    }

    /// When the peer disappears the transport flips closed and the heartbeat
    /// task must stop rather than linger or keep pinging.
    #[tokio::test(start_paused = true)]
    async fn heartbeat_task_exits_when_peer_is_gone() {
        let runtime = tokio::runtime::Handle::current();
        let baseline = runtime.metrics().num_alive_tasks();
        let (client, peer_io) = tokio::io::duplex(64 * 1024);
        let rpc = Arc::new(Transport::start(client));
        let peer = Peer::start(peer_io, "incarnation-1", PingMode::Reply).await;
        rpc.start_heartbeat("incarnation-1".into());
        settle().await;
        tokio::time::advance(HEARTBEAT_INTERVAL + Duration::from_millis(1)).await;
        settle_until(|| peer.pings() == 1).await;
        assert!(!rpc.is_closed());

        peer.stop().await;
        settle_until(|| rpc.is_closed()).await;
        tokio::time::advance(HEARTBEAT_INTERVAL + Duration::from_millis(1)).await;
        settle().await;
        assert!(rpc.is_closed());
        settle_until(|| runtime.metrics().num_alive_tasks() == baseline).await;
    }
}
