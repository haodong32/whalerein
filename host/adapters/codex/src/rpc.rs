//! JSON-RPC correlation for the App Server connection.
//!
//! One reader task owns the inbound half of the transport; one writer task owns
//! the outbound half. Responses are correlated by request id, server-initiated
//! requests are forwarded to the connection's request handler, and
//! notifications are broadcast to watchers. A transport loss fails every
//! outstanding request; callers must never resend a mutation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use whalerein_adapter_jsonrpc::{PendingRequests, RequestIds};

use crate::protocol::{parse_incoming, Incoming, JsonId, RpcError};
use crate::transport::{JsonReader, JsonWriter, TransportError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// The write or the connection failed after the frame entered the writer
    /// queue. The native side may have received it.
    Transport,
    /// No response arrived within the request deadline. The request may have
    /// executed, so mutations must be reported as uncertain.
    Timeout,
    /// The request never entered the writer queue (the connection was already
    /// dead or the queue closed/timed out before accepting it). A mutation
    /// that returns this kind provably had no native effect.
    NotSent,
}

#[derive(Clone, Debug)]
pub(crate) struct RpcFailure {
    pub kind: FailureKind,
    pub detail: String,
}

impl RpcFailure {
    fn transport(detail: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Transport,
            detail: detail.into(),
        }
    }

    fn timeout(detail: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::Timeout,
            detail: detail.into(),
        }
    }

    fn not_sent(detail: impl Into<String>) -> Self {
        Self {
            kind: FailureKind::NotSent,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ServerRequest {
    pub id: JsonId,
    pub method: String,
    pub params: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct Notification {
    pub method: String,
    pub params: Value,
}

struct Outbound {
    value: Value,
    ack: Option<oneshot::Sender<Result<(), TransportError>>>,
}

/// Bound on frames queued for the single writer task.
const OUTBOUND_CAPACITY: usize = 64;

pub(crate) struct RpcClient {
    ids: RequestIds,
    outbound: mpsc::Sender<Outbound>,
    pending: PendingRequests<JsonId, Result<Value, RpcError>>,
    alive: AtomicBool,
    stop: watch::Sender<bool>,
    requests: mpsc::Sender<ServerRequest>,
    notifications: broadcast::Sender<Notification>,
    timeout: Duration,
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        // The reader/writer tasks only hold weak references so that dropping
        // the last client handle detaches from the App Server. Signal them
        // before the outbound channel and transport are dropped.
        self.mark_dead();
    }
}

impl RpcClient {
    /// Start the reader/writer tasks. The returned request receiver must be
    /// consumed by the connection so server-initiated requests are answered.
    pub(crate) fn start(
        mut writer: Box<dyn JsonWriter>,
        mut reader: Box<dyn JsonReader>,
        timeout: Duration,
    ) -> (Arc<Self>, mpsc::Receiver<ServerRequest>) {
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Outbound>(OUTBOUND_CAPACITY);
        let (request_tx, request_rx) = mpsc::channel::<ServerRequest>(32);
        let (notification_tx, _) = broadcast::channel::<Notification>(256);
        let (stop_tx, stop_rx) = watch::channel(false);
        let client = Arc::new(Self {
            ids: RequestIds::default(),
            outbound: outbound_tx,
            pending: PendingRequests::new(usize::MAX),
            alive: AtomicBool::new(true),
            stop: stop_tx,
            requests: request_tx,
            notifications: notification_tx,
            timeout,
        });

        let writer_client = Arc::downgrade(&client);
        let mut writer_stop = stop_rx.clone();
        tokio::spawn(async move {
            loop {
                let outbound = tokio::select! {
                    _ = writer_stop.wait_for(|stopped| *stopped) => break,
                    outbound = outbound_rx.recv() => match outbound {
                        Some(outbound) => outbound,
                        None => break,
                    },
                };
                // A transport write can block indefinitely when the peer stops
                // draining the pipe. Race it against the stop signal so
                // dropping or closing the client tears the writer task down
                // instead of leaking it behind a stalled peer. Frames written
                // before the cancelled one are already complete and keep their
                // order; the writer breaks immediately after cancelling, so no
                // later frame can be appended behind a truncated one.
                let result = tokio::select! {
                    _ = writer_stop.wait_for(|stopped| *stopped) => None,
                    result = writer.write(outbound.value) => Some(result),
                };
                let Some(result) = result else {
                    // Fail the acknowledgement promptly instead of leaving the
                    // caller to wait for the connection deadline.
                    if let Some(ack) = outbound.ack {
                        let _ = ack.send(Err(TransportError::Closed));
                    }
                    break;
                };
                let failed = result.is_err();
                if let Some(ack) = outbound.ack {
                    let _ = ack.send(result);
                }
                if failed {
                    if let Some(client) = writer_client.upgrade() {
                        client.mark_dead();
                    }
                    break;
                }
            }
            writer.close().await;
        });

        let reader_client = Arc::downgrade(&client);
        let mut reader_stop = stop_rx;
        tokio::spawn(async move {
            loop {
                let value = tokio::select! {
                    _ = reader_stop.wait_for(|stopped| *stopped) => break,
                    read = reader.read() => match read {
                        Ok(Some(value)) => value,
                        Ok(None) | Err(_) => {
                            if let Some(client) = reader_client.upgrade() {
                                client.mark_dead();
                            }
                            break;
                        }
                    },
                };
                let Some(client) = reader_client.upgrade() else {
                    break;
                };
                match parse_incoming(value) {
                    Ok(Incoming::Response { id, result }) => {
                        client.pending.complete(&id, result);
                    }
                    Ok(Incoming::Request { id, method, params }) => {
                        if client
                            .requests
                            .send(ServerRequest { id, method, params })
                            .await
                            .is_err()
                        {
                            // Nobody can answer server-initiated requests
                            // anymore; fail closed instead of leaving the
                            // connection alive with a stopped reader.
                            client.mark_dead();
                            break;
                        }
                    }
                    Ok(Incoming::Notification { method, params }) => {
                        let _ = client.notifications.send(Notification { method, params });
                    }
                    Err(detail) => {
                        client
                            .notifications
                            .send(Notification {
                                method: "__protocol/error".into(),
                                params: json!({"detail": detail}),
                            })
                            .ok();
                        client.mark_dead();
                        break;
                    }
                }
            }
        });

        (client, request_rx)
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Notification> {
        self.notifications.subscribe()
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub(crate) async fn wait_closed(&self) {
        // The stop watch is level-triggered: subscribing after a close observes
        // `true`, and a concurrent close wakes the wait. A `Notify` waiter that
        // registers between the final liveness check and its first poll would
        // miss `notify_waiters` and leave the approval/question cleanup blocked.
        let mut stop = self.stop.subscribe();
        let _ = stop.wait_for(|stopped| *stopped).await;
    }

    /// Detach the transport: fail outstanding requests, stop both tasks and
    /// close the writer. Idempotent.
    pub(crate) fn close(&self) {
        self.mark_dead();
    }

    fn mark_dead(&self) {
        if !self.alive.swap(false, Ordering::SeqCst) {
            return;
        }
        self.pending.close();
        self.stop.send_replace(true);
    }

    fn take_id(&self) -> JsonId {
        JsonId::Number(self.ids.next() as i64)
    }

    /// Send a request and await its response. Transport failure/timeout are
    /// reported as `RpcFailure`; a protocol error from the server is `Ok(Err)`.
    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Result<Value, RpcError>, RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::not_sent("connection is not alive"));
        }
        let id = self.take_id();
        let (_pending, receiver) = self.pending.register(id.clone()).map_err(|error| {
            RpcFailure::not_sent(match error {
                whalerein_adapter_jsonrpc::RegisterError::Closed => "connection is not alive",
                whalerein_adapter_jsonrpc::RegisterError::Busy => "request ID is already pending",
            })
        })?;
        let value = json!({"id": id, "method": method, "params": params});
        // The deadline bounds the whole exchange, including waiting for space
        // in a full writer queue behind a blocked transport write. Only a frame
        // that entered the queue can have reached the native side; a deadline
        // that expires before that point proves the request was never sent.
        let mut queued = false;
        let exchange = async {
            self.outbound
                .send(Outbound { value, ack: None })
                .await
                .map_err(|_| RpcFailure::not_sent("writer is closed"))?;
            queued = true;
            receiver
                .await
                .map_err(|_| RpcFailure::transport("connection dropped the request"))
        };
        match tokio::time::timeout(self.timeout, exchange).await {
            Ok(result) => result,
            Err(_) if !queued => Err(RpcFailure::not_sent(format!(
                "{method} could not be queued before the deadline"
            ))),
            Err(_) => Err(RpcFailure::timeout(format!(
                "{method} did not answer within the deadline"
            ))),
        }
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::transport("connection is not alive"));
        }
        let send = self.outbound.send(Outbound {
            value: json!({"method": method, "params": params}),
            ack: None,
        });
        match tokio::time::timeout(self.timeout, send).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(RpcFailure::transport("writer is closed")),
            Err(_) => Err(RpcFailure::timeout("notification write timed out")),
        }
    }

    async fn write_response(&self, value: Value) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::transport("connection is not alive"));
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        let write = async {
            self.outbound
                .send(Outbound {
                    value,
                    ack: Some(ack_tx),
                })
                .await
                .map_err(|_| RpcFailure::transport("writer is closed"))?;
            match ack_rx.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(RpcFailure::transport(error.to_string())),
                Err(_) => Err(RpcFailure::transport("writer dropped the response")),
            }
        };
        match tokio::time::timeout(self.timeout, write).await {
            Ok(result) => result,
            Err(_) => Err(RpcFailure::timeout("response write timed out")),
        }
    }

    /// Write a response to a server-initiated request and wait until it reaches
    /// the transport. A successful write is acceptance, not proof of the native
    /// outcome.
    pub(crate) async fn respond(&self, id: &JsonId, result: Value) -> Result<(), RpcFailure> {
        self.write_response(json!({"id": id, "result": result}))
            .await
    }

    pub(crate) async fn respond_error(
        &self,
        id: &JsonId,
        code: i64,
        message: &str,
    ) -> Result<(), RpcFailure> {
        self.write_response(json!({"id": id, "error": {"code": code, "message": message}}))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;
    use tokio::sync::Notify;

    struct ChannelWriter {
        sender: StdMutex<Option<mpsc::UnboundedSender<Value>>>,
        closed: StdMutex<bool>,
    }

    #[async_trait]
    impl JsonWriter for ChannelWriter {
        async fn write(&mut self, value: Value) -> Result<(), TransportError> {
            if let Some(sender) = self.sender.lock().unwrap().as_ref() {
                let _ = sender.send(value);
                Ok(())
            } else {
                Err(TransportError::Closed)
            }
        }

        async fn close(&mut self) {
            *self.closed.lock().unwrap() = true;
        }
    }

    struct ChannelReader {
        receiver: mpsc::UnboundedReceiver<Value>,
    }

    #[async_trait]
    impl JsonReader for ChannelReader {
        async fn read(&mut self) -> Result<Option<Value>, TransportError> {
            Ok(self.receiver.recv().await)
        }
    }

    fn channels() -> (
        ChannelWriter,
        mpsc::UnboundedReceiver<Value>,
        ChannelReader,
        mpsc::UnboundedSender<Value>,
    ) {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        (
            ChannelWriter {
                sender: StdMutex::new(Some(out_tx)),
                closed: StdMutex::new(false),
            },
            out_rx,
            ChannelReader { receiver: in_rx },
            in_tx,
        )
    }

    #[tokio::test]
    async fn request_is_correlated_with_its_response() {
        let (writer, mut outbound, reader, inbound) = channels();
        let (client, _requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        let call = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.request("thread/list", json!({})).await }
        });
        let request = outbound.recv().await.unwrap();
        let id = request["id"].clone();
        inbound
            .send(json!({"id": id, "result": {"data": []}}))
            .unwrap();
        let result = call.await.unwrap().unwrap().unwrap();
        assert_eq!(result["data"], json!([]));
    }

    #[tokio::test]
    async fn server_requests_are_forwarded_and_answerable() {
        let (writer, mut outbound, reader, inbound) = channels();
        let (client, mut requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        inbound
            .send(json!({"id": 7, "method": "item/tool/requestUserInput", "params": {}}))
            .unwrap();
        let request = requests.recv().await.unwrap();
        assert_eq!(request.method, "item/tool/requestUserInput");
        let respond = tokio::spawn({
            let client = Arc::clone(&client);
            let id = request.id.clone();
            async move { client.respond(&id, json!({"answers": {}})).await }
        });
        let frame = outbound.recv().await.unwrap();
        assert_eq!(frame["id"], json!(7));
        respond.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dropping_the_transport_fails_outstanding_requests() {
        let (writer, _outbound, reader, inbound) = channels();
        let client = Arc::new({
            let (client, _requests) =
                RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(5));
            client
        });
        let call = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.request("thread/read", json!({})).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(inbound);
        let failure = call.await.unwrap().unwrap_err();
        assert_eq!(failure.kind, FailureKind::Transport);
    }

    #[tokio::test]
    async fn timeout_is_reported_as_uncertain_kind() {
        let (writer, _outbound, reader, _inbound) = channels();
        let (client, _requests) = RpcClient::start(
            Box::new(writer),
            Box::new(reader),
            Duration::from_millis(30),
        );
        let failure = client.request("turn/start", json!({})).await.unwrap_err();
        assert_eq!(failure.kind, FailureKind::Timeout);
    }

    #[tokio::test]
    async fn request_after_the_transport_died_is_not_sent() {
        let (writer, _outbound, reader, inbound) = channels();
        let (client, _requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        drop(inbound);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!client.is_alive());
        let failure = client.request("turn/start", json!({})).await.unwrap_err();
        assert_eq!(failure.kind, FailureKind::NotSent);
    }

    #[tokio::test]
    async fn notify_writes_without_an_id() {
        let (writer, mut outbound, reader, _inbound) = channels();
        let (client, _requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        client.notify("initialized", json!({})).await.unwrap();
        let frame = outbound.recv().await.unwrap();
        assert_eq!(frame["method"], "initialized");
        assert!(frame.get("id").is_none());
    }

    #[tokio::test]
    async fn respond_after_transport_loss_is_an_error() {
        let (writer, _outbound, reader, inbound) = channels();
        let (client, mut requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        inbound
            .send(json!({"id": 9, "method": "item/commandExecution/requestApproval", "params": {}}))
            .unwrap();
        let request = requests.recv().await.unwrap();
        drop(inbound);
        // Let the reader observe the closed transport.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(client
            .respond(&request.id, json!({"decision":"accept"}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn respond_error_writes_an_error_frame() {
        let (writer, mut outbound, reader, inbound) = channels();
        let (client, mut requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        inbound
            .send(json!({"id": "r1", "method": "unknown/method", "params": {}}))
            .unwrap();
        let request = requests.recv().await.unwrap();
        let fail = tokio::spawn({
            let client = Arc::clone(&client);
            let id = request.id.clone();
            async move { client.respond_error(&id, -32601, "unsupported").await }
        });
        let frame = outbound.recv().await.unwrap();
        assert_eq!(frame["id"], json!("r1"));
        assert_eq!(frame["error"]["code"], json!(-32601));
        assert_eq!(frame["error"]["message"], json!("unsupported"));
        fail.await.unwrap().unwrap();
    }

    struct ErrorReader;

    #[async_trait]
    impl JsonReader for ErrorReader {
        async fn read(&mut self) -> Result<Option<Value>, TransportError> {
            Err(TransportError::Io("socket failed".into()))
        }
    }

    #[tokio::test]
    async fn reader_errors_mark_the_connection_dead() {
        let (writer, _outbound, _reader, _inbound) = channels();
        let (client, _requests) = RpcClient::start(
            Box::new(writer),
            Box::new(ErrorReader),
            Duration::from_secs(2),
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!client.is_alive());
        let failure = client.request("thread/list", json!({})).await.unwrap_err();
        assert_eq!(failure.kind, FailureKind::NotSent);
        assert!(client.notify("initialized", json!({})).await.is_err());
        assert!(client.respond(&JsonId::Number(1), json!({})).await.is_err());
        assert!(client
            .respond_error(&JsonId::Number(1), -1, "no")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn protocol_errors_are_published_and_close_the_connection() {
        let (writer, _outbound, reader, inbound) = channels();
        let (client, _requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        let mut notifications = client.subscribe();
        inbound.send(json!(5)).unwrap();
        let notification = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(notification.method, "__protocol/error");
        assert!(notification.params["detail"]
            .as_str()
            .unwrap()
            .contains("JSON object"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!client.is_alive());
    }

    struct FailingWriter {
        closed: Arc<std::sync::atomic::AtomicBool>,
        writes: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl JsonWriter for FailingWriter {
        async fn write(&mut self, _value: Value) -> Result<(), TransportError> {
            if self
                .writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                == 0
            {
                Ok(())
            } else {
                Err(TransportError::Closed)
            }
        }

        async fn close(&mut self) {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn writer_failures_are_reported_to_responses_and_close_the_writer() {
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (writer, _outbound, reader, _inbound) = channels();
        drop(writer);
        let (client, _requests) = RpcClient::start(
            Box::new(FailingWriter {
                closed: Arc::clone(&closed),
                writes: std::sync::atomic::AtomicUsize::new(0),
            }),
            Box::new(reader),
            Duration::from_secs(2),
        );
        client
            .respond(&JsonId::Number(3), json!({"ok": true}))
            .await
            .unwrap();
        let failure = client
            .respond_error(&JsonId::Number(4), -1, "no")
            .await
            .unwrap_err();
        assert_eq!(failure.kind, FailureKind::Transport);
        assert!(failure.detail.contains("closed"));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!client.is_alive());
    }

    struct SlowWriter;

    #[async_trait]
    impl JsonWriter for SlowWriter {
        async fn write(&mut self, _value: Value) -> Result<(), TransportError> {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(())
        }

        async fn close(&mut self) {}
    }

    #[tokio::test]
    async fn response_write_timeouts_are_reported_as_timeouts() {
        let (writer, _outbound, reader, _inbound) = channels();
        drop(writer);
        let (client, _requests) = RpcClient::start(
            Box::new(SlowWriter),
            Box::new(reader),
            Duration::from_millis(20),
        );
        let failure = client
            .respond(&JsonId::Number(5), json!({}))
            .await
            .unwrap_err();
        assert_eq!(failure.kind, FailureKind::Timeout);
        let failure = client
            .respond_error(&JsonId::Number(6), -1, "no")
            .await
            .unwrap_err();
        assert_eq!(failure.kind, FailureKind::Timeout);
    }

    #[tokio::test]
    async fn wait_closed_returns_immediately_when_already_dead() {
        let (writer, _outbound, _reader, inbound) = channels();
        let (client, _requests) = RpcClient::start(
            Box::new(writer),
            Box::new(ErrorReader),
            Duration::from_secs(2),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!client.is_alive());
        tokio::time::timeout(Duration::from_secs(1), client.wait_closed())
            .await
            .expect("already dead");
        drop(inbound);
    }

    #[tokio::test]
    async fn wait_closed_wakes_when_the_transport_dies() {
        let (writer, _outbound, reader, inbound) = channels();
        let (client, _requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        let waiter = tokio::spawn({
            let client = Arc::clone(&client);
            async move { client.wait_closed().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(inbound);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter finished")
            .unwrap();
    }

    #[tokio::test]
    async fn dropping_the_request_receiver_stops_server_request_forwarding() {
        let (writer, _outbound, reader, inbound) = channels();
        let (client, requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        drop(requests);
        inbound
            .send(json!({"id": 1, "method": "unknown/method", "params": {}}))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !client.is_alive(),
            "an undeliverable server request must fail the connection closed"
        );
        drop(inbound);
        drop(client);
    }

    struct PendingReader;

    #[async_trait]
    impl JsonReader for PendingReader {
        async fn read(&mut self) -> Result<Option<Value>, TransportError> {
            std::future::pending().await
        }
    }

    struct TrackingWriter {
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl JsonWriter for TrackingWriter {
        async fn write(&mut self, _value: Value) -> Result<(), TransportError> {
            Ok(())
        }

        async fn close(&mut self) {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn dropping_the_client_closes_the_writer() {
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (client, _requests) = RpcClient::start(
            Box::new(TrackingWriter {
                closed: Arc::clone(&closed),
            }),
            Box::new(PendingReader),
            Duration::from_secs(2),
        );
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !closed.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("dropping the client must close the transport writer");
    }

    /// A writer whose first frame never reaches the transport, modelling a
    /// peer pipe that is not drained. `started` proves the writer task is
    /// blocked inside `write`, not merely queued behind it.
    struct BlockedWriteWriter {
        started: Arc<Notify>,
        closed: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl JsonWriter for BlockedWriteWriter {
        async fn write(&mut self, _value: Value) -> Result<(), TransportError> {
            self.started.notify_one();
            std::future::pending::<Result<(), TransportError>>().await
        }

        async fn close(&mut self) {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Start a client whose writer blocks inside its first transport write.
    /// Returns the client plus the `started` notification and the `closed`
    /// flag set by the writer's `close`.
    async fn blocked_writer_client(
        timeout: Duration,
    ) -> (
        Arc<RpcClient>,
        Arc<Notify>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let started = Arc::new(Notify::new());
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (client, _requests) = RpcClient::start(
            Box::new(BlockedWriteWriter {
                started: Arc::clone(&started),
                closed: Arc::clone(&closed),
            }),
            Box::new(PendingReader),
            timeout,
        );
        (client, started, closed)
    }

    /// Queue one notification and wait until the writer task is blocked inside
    /// the transport write.
    async fn hold_the_blocked_writer(client: &RpcClient, started: &Notify) {
        client.notify("hold-the-writer", json!({})).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("the writer task must reach the blocking transport write");
    }

    /// Regression: dropping the client while a write is blocked must stop the
    /// writer task and close the transport. Before the stop signal raced the
    /// write, the writer task stayed blocked forever (leaking the task and the
    /// transport until the peer drained the pipe).
    #[tokio::test]
    async fn dropping_the_client_cancels_a_blocked_write_and_closes_the_writer() {
        let (client, started, closed) = blocked_writer_client(Duration::from_secs(30)).await;
        hold_the_blocked_writer(&client, &started).await;
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !closed.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a blocked write must not keep the writer task alive after the client is dropped");
    }

    /// A response whose write is cancelled by stop must fail promptly with a
    /// transport failure instead of leaving the caller to wait for the
    /// connection deadline.
    #[tokio::test]
    async fn stopping_the_client_reports_a_cancelled_write_to_the_awaiting_response() {
        let (client, started, closed) = blocked_writer_client(Duration::from_secs(30)).await;
        let respond = tokio::spawn({
            let client = Arc::clone(&client);
            let id = JsonId::Number(1);
            async move { client.respond(&id, json!({})).await }
        });
        // The response frame is the write the writer blocks in, so the
        // cancellation acknowledgement is the one it is waiting for.
        tokio::time::timeout(Duration::from_secs(2), started.notified())
            .await
            .expect("the writer task must reach the blocking transport write");
        client.close();
        let failure = tokio::time::timeout(Duration::from_secs(2), respond)
            .await
            .expect("a cancelled write must not leave the response waiting for the deadline")
            .unwrap()
            .unwrap_err();
        assert_eq!(failure.kind, FailureKind::Transport);
        assert_eq!(failure.detail, "transport closed");
        tokio::time::timeout(Duration::from_secs(2), async {
            while !closed.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a stopped connection must close the transport writer");
    }

    /// The stop signal only guards a blocked write: frames that reach the
    /// writer while it is alive keep their FIFO order and their
    /// acknowledgements, matching the framing behavior before the fix.
    #[tokio::test]
    async fn frames_written_before_stop_keep_their_order_and_acknowledgements() {
        let (writer, mut outbound, reader, _inbound) = channels();
        let (client, _requests) =
            RpcClient::start(Box::new(writer), Box::new(reader), Duration::from_secs(2));
        client.notify("first", json!({})).await.unwrap();
        client.notify("second", json!({})).await.unwrap();
        client
            .respond(&JsonId::Number(7), json!({"ok": true}))
            .await
            .unwrap();
        let first = outbound.recv().await.unwrap();
        let second = outbound.recv().await.unwrap();
        let third = outbound.recv().await.unwrap();
        assert_eq!(first["method"], json!("first"));
        assert_eq!(second["method"], json!("second"));
        assert_eq!(third["id"], json!(7));
        assert_eq!(third["result"], json!({"ok": true}));
    }

    struct BlockingWriter {
        started: Arc<Notify>,
    }

    #[async_trait]
    impl JsonWriter for BlockingWriter {
        async fn write(&mut self, _value: Value) -> Result<(), TransportError> {
            self.started.notify_one();
            std::future::pending::<Result<(), TransportError>>().await
        }

        async fn close(&mut self) {}
    }

    /// Block the writer on its first frame, then fill every outbound queue slot
    /// behind it. The next caller must wait for writer capacity.
    async fn full_outbound_queue(
        timeout: Duration,
    ) -> (Arc<RpcClient>, mpsc::Receiver<ServerRequest>) {
        let started = Arc::new(Notify::new());
        let (client, requests) = RpcClient::start(
            Box::new(BlockingWriter {
                started: Arc::clone(&started),
            }),
            Box::new(PendingReader),
            timeout,
        );
        client.notify("hold-the-writer", json!({})).await.unwrap();
        started.notified().await;
        for _ in 0..OUTBOUND_CAPACITY {
            client.notify("fill-the-queue", json!({})).await.unwrap();
        }
        (client, requests)
    }

    #[tokio::test]
    async fn request_deadline_covers_a_full_outbound_queue() {
        let (client, _requests) = full_outbound_queue(Duration::from_millis(50)).await;
        let failure = tokio::time::timeout(
            Duration::from_secs(1),
            client.request("turn/start", json!({})),
        )
        .await
        .expect("a full outbound queue must not outlive the request deadline")
        .unwrap_err();
        assert_eq!(
            failure.kind,
            FailureKind::NotSent,
            "a frame still waiting for queue capacity was never sent"
        );
    }

    #[tokio::test]
    async fn response_deadlines_cover_a_full_outbound_queue() {
        let (client, _requests) = full_outbound_queue(Duration::from_millis(50)).await;
        let respond = tokio::time::timeout(
            Duration::from_secs(1),
            client.respond(&JsonId::Number(1), json!({})),
        )
        .await;
        let respond_error = tokio::time::timeout(
            Duration::from_secs(1),
            client.respond_error(&JsonId::Number(2), -1, "no"),
        )
        .await;
        let respond = respond
            .expect("a full outbound queue must not outlive the response deadline")
            .unwrap_err();
        let respond_error = respond_error
            .expect("a full outbound queue must not outlive the response deadline")
            .unwrap_err();
        assert_eq!(respond.kind, FailureKind::Timeout);
        assert_eq!(respond_error.kind, FailureKind::Timeout);
    }

    #[tokio::test]
    async fn notify_has_a_deadline_when_the_outbound_queue_is_full() {
        let (client, _requests) = full_outbound_queue(Duration::from_millis(50)).await;
        let failure = tokio::time::timeout(
            Duration::from_secs(1),
            client.notify("initialized", json!({})),
        )
        .await
        .expect("a full outbound queue must not make notify wait forever")
        .unwrap_err();
        assert_eq!(failure.kind, FailureKind::Timeout);
    }
}
