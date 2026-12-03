//! One bounded NDJSON transport for requests and notifications.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use whalerein_hub::AdapterError;

use crate::protocol::{Initialize, Notification, RpcError, MAX_FRAME_BYTES, PROTOCOL_VERSION};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const MAX_REQUESTS: usize = 32;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RpcFailure {
    #[error("DSH App Server connection is closed")]
    Closed,
    #[error("DSH App Server installation needs repair or a restart")]
    Blocked,
    #[error("DSH App Server request timed out")]
    Timeout,
    #[error("DSH App Server request exceeds the frame limit")]
    FrameLimit,
    #[error("DSH App Server is handling too many requests")]
    Busy,
    #[error("DSH App Server rejected the request ({code})", code = .0.code)]
    Remote(RpcError),
}

impl From<RpcFailure> for AdapterError {
    fn from(error: RpcFailure) -> Self {
        match &error {
            RpcFailure::Remote(remote) if matches!(remote.code, -32001 | -32601) => {
                Self::Unsupported
            }
            RpcFailure::Remote(_) | RpcFailure::FrameLimit => Self::Protocol(error.to_string()),
            RpcFailure::Blocked => Self::AttachmentRejected(error.to_string()),
            _ => Self::Transport(error.to_string()),
        }
    }
}

type Response = Result<Value, RpcError>;

struct Shared {
    pending: Mutex<HashMap<u64, oneshot::Sender<Response>>>,
    notifications: broadcast::Sender<Notification>,
    closed: watch::Sender<bool>,
}

impl Shared {
    fn close(&self) {
        self.closed.send_replace(true);
        self.pending.lock().expect("pending RPC lock").clear();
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
            let params = object.get("params")?.clone();
            if !params.is_object() {
                return None;
            }
            let _ = self.notifications.send(Notification { method, params });
            return Some(());
        }
        let id = object.get("id")?.as_u64()?;
        let response = match (object.get("result"), object.get("error")) {
            (Some(result), None) => Ok(result.clone()),
            (None, Some(error)) => Err(serde_json::from_value(error.clone()).ok()?),
            _ => return None,
        };
        if let Some(sender) = self.pending.lock().expect("pending RPC lock").remove(&id) {
            let _ = sender.send(response);
        }
        Some(())
    }
}

struct Pending<'a> {
    shared: &'a Shared,
    id: u64,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.shared
            .pending
            .lock()
            .expect("pending RPC lock")
            .remove(&self.id);
    }
}

pub(crate) struct Transport {
    next_id: AtomicU64,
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
            .map_err(|_| AdapterError::Protocol("invalid DSH App Server handshake".into()))?;
        if hello.protocol_version != PROTOCOL_VERSION {
            return Err(AdapterError::Protocol(
                "DSH App Server protocol mismatch".into(),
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
            pending: Mutex::new(HashMap::new()),
            notifications,
            closed,
        });
        tokio::spawn(read_loop(BufReader::new(reader), Arc::clone(&shared)));
        tokio::spawn(write_loop(writer, receiver, Arc::clone(&shared)));
        Self {
            next_id: AtomicU64::new(1),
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
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut frame = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        }))
        .expect("JSON values are serializable");
        if frame.len() > MAX_FRAME_BYTES {
            return Err(RpcFailure::FrameLimit);
        }
        frame.push(b'\n');

        let (sender, receiver) = oneshot::channel();
        {
            let mut pending = self.shared.pending.lock().expect("pending RPC lock");
            if *self.shared.closed.borrow() {
                return Err(RpcFailure::Closed);
            }
            if pending.len() >= MAX_REQUESTS {
                return Err(RpcFailure::Busy);
            }
            pending.insert(id, sender);
        }
        let _pending = Pending {
            shared: &self.shared,
            id,
        };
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

async fn read_frame(reader: &mut (impl AsyncBufReadExt + Unpin)) -> io::Result<Option<Value>> {
    let mut bytes = Vec::new();
    let read = reader
        .take((MAX_FRAME_BYTES + 2) as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    if read == 0 {
        return Ok(None);
    }
    if read > MAX_FRAME_BYTES + 1 || bytes.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid DSH frame length",
        ));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(io::Error::other)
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
        assert!(rpc.shared.pending.lock().unwrap().is_empty());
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
        assert!(rpc.shared.pending.lock().unwrap().is_empty());
        rpc.close();
        assert!(matches!(
            rpc.request("closed", json!({})).await,
            Err(RpcFailure::Closed)
        ));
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
