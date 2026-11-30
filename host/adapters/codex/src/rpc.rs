//! JSON-RPC correlation for the App Server connection.
//!
//! One reader task owns the inbound half of the transport; one writer task owns
//! the outbound half. Responses are correlated by request id, server-initiated
//! requests are forwarded to the connection's request handler, and
//! notifications are broadcast to watchers. A transport loss fails every
//! outstanding request; callers must never resend a mutation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Notify};

use crate::protocol::{parse_incoming, Incoming, JsonId, RpcError};
use crate::transport::{JsonReader, JsonWriter, TransportError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// The write or the connection failed.
    Transport,
    /// No response arrived within the request deadline. The request may have
    /// executed, so mutations must be reported as uncertain.
    Timeout,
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

struct Pending {
    sender: oneshot::Sender<Result<Value, RpcError>>,
}

pub(crate) struct RpcClient {
    next_id: AtomicI64,
    outbound: mpsc::Sender<Outbound>,
    pending: Mutex<HashMap<JsonId, Pending>>,
    alive: AtomicBool,
    closed: Notify,
    requests: mpsc::Sender<ServerRequest>,
    notifications: broadcast::Sender<Notification>,
    timeout: Duration,
}

impl RpcClient {
    /// Start the reader/writer tasks. The returned request receiver must be
    /// consumed by the connection so server-initiated requests are answered.
    pub(crate) fn start(
        mut writer: Box<dyn JsonWriter>,
        mut reader: Box<dyn JsonReader>,
        timeout: Duration,
    ) -> (Arc<Self>, mpsc::Receiver<ServerRequest>) {
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Outbound>(64);
        let (request_tx, request_rx) = mpsc::channel::<ServerRequest>(32);
        let (notification_tx, _) = broadcast::channel::<Notification>(256);
        let client = Arc::new(Self {
            next_id: AtomicI64::new(1),
            outbound: outbound_tx,
            pending: Mutex::new(HashMap::new()),
            alive: AtomicBool::new(true),
            closed: Notify::new(),
            requests: request_tx,
            notifications: notification_tx,
            timeout,
        });

        let writer_client = Arc::clone(&client);
        tokio::spawn(async move {
            while let Some(outbound) = outbound_rx.recv().await {
                let result = writer.write(outbound.value).await;
                let failed = result.is_err();
                if let Some(ack) = outbound.ack {
                    let _ = ack.send(result);
                }
                if failed {
                    writer_client.mark_dead("transport write failed").await;
                    break;
                }
            }
            writer.close().await;
        });

        let reader_client = Arc::clone(&client);
        tokio::spawn(async move {
            loop {
                match reader.read().await {
                    Ok(Some(value)) => match parse_incoming(value) {
                        Ok(Incoming::Response { id, result }) => {
                            let pending = reader_client.pending.lock().await.remove(&id);
                            if let Some(pending) = pending {
                                let _ = pending.sender.send(result);
                            }
                        }
                        Ok(Incoming::Request { id, method, params }) => {
                            if reader_client
                                .requests
                                .send(ServerRequest { id, method, params })
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(Incoming::Notification { method, params }) => {
                            let _ = reader_client
                                .notifications
                                .send(Notification { method, params });
                        }
                        Err(detail) => {
                            reader_client
                                .notifications
                                .send(Notification {
                                    method: "__protocol/error".into(),
                                    params: json!({"detail": detail}),
                                })
                                .ok();
                            reader_client.mark_dead("protocol error").await;
                            break;
                        }
                    },
                    Ok(None) => {
                        reader_client.mark_dead("transport closed").await;
                        break;
                    }
                    Err(error) => {
                        reader_client.mark_dead(&error.to_string()).await;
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
        if !self.is_alive() {
            return;
        }
        let notified = self.closed.notified();
        if !self.is_alive() {
            return;
        }
        notified.await;
    }

    async fn mark_dead(&self, detail: &str) {
        if !self.alive.swap(false, Ordering::SeqCst) {
            return;
        }
        let mut pending = self.pending.lock().await;
        // Dropping the response senders wakes every waiter with a transport
        // failure; `detail` is retained by the connection-level diagnostics.
        let _ = detail;
        pending.clear();
        self.closed.notify_waiters();
    }

    fn take_id(&self) -> JsonId {
        JsonId::Number(self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    /// Send a request and await its response. Transport failure/timeout are
    /// reported as `RpcFailure`; a protocol error from the server is `Ok(Err)`.
    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Result<Value, RpcError>, RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::transport("connection is not alive"));
        }
        let id = self.take_id();
        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .await
            .insert(id.clone(), Pending { sender });
        let value = json!({"id": id, "method": method, "params": params});
        if self
            .outbound
            .send(Outbound { value, ack: None })
            .await
            .is_err()
        {
            self.pending.lock().await.remove(&id);
            return Err(RpcFailure::transport("writer is closed"));
        }
        match tokio::time::timeout(self.timeout, receiver).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err(RpcFailure::transport("connection dropped the request")),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(RpcFailure::timeout(format!(
                    "{method} did not answer within the deadline"
                )))
            }
        }
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::transport("connection is not alive"));
        }
        self.outbound
            .send(Outbound {
                value: json!({"method": method, "params": params}),
                ack: None,
            })
            .await
            .map_err(|_| RpcFailure::transport("writer is closed"))
    }

    /// Write a response to a server-initiated request and wait until it reaches
    /// the transport. A successful write is acceptance, not proof of the native
    /// outcome.
    pub(crate) async fn respond(&self, id: &JsonId, result: Value) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::transport("connection is not alive"));
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        self.outbound
            .send(Outbound {
                value: json!({"id": id, "result": result}),
                ack: Some(ack_tx),
            })
            .await
            .map_err(|_| RpcFailure::transport("writer is closed"))?;
        match tokio::time::timeout(self.timeout, ack_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => Err(RpcFailure::transport(error.to_string())),
            Ok(Err(_)) => Err(RpcFailure::transport("writer dropped the response")),
            Err(_) => Err(RpcFailure::timeout("response write timed out")),
        }
    }

    pub(crate) async fn respond_error(
        &self,
        id: &JsonId,
        code: i64,
        message: &str,
    ) -> Result<(), RpcFailure> {
        if !self.is_alive() {
            return Err(RpcFailure::transport("connection is not alive"));
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        self.outbound
            .send(Outbound {
                value: json!({"id": id, "error": {"code": code, "message": message}}),
                ack: Some(ack_tx),
            })
            .await
            .map_err(|_| RpcFailure::transport("writer is closed"))?;
        match tokio::time::timeout(self.timeout, ack_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => Err(RpcFailure::transport(error.to_string())),
            Ok(Err(_)) => Err(RpcFailure::transport("writer dropped the response")),
            Err(_) => Err(RpcFailure::timeout("response write timed out")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex as StdMutex;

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
}
