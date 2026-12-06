//! Larger DSH calls use bounded envelopes on the same initialized connection.

use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};

use crate::protocol::{RpcError, MAX_FRAME_BYTES};
use crate::transport::{RpcFailure, Transport};

const LIMIT: usize = 100 * 1024 * 1024;
const CHUNK: usize = 2 * 1024 * 1024;

pub(crate) fn supports(hello: &crate::protocol::Initialize, method: &str) -> bool {
    hello.supports("rpc.bulk")
        && matches!(
            method,
            "session.state" | "session.send" | "queue.read" | "queue.update"
        )
}

pub(crate) async fn request(
    transport: &Arc<Transport>,
    method: &str,
    params: Value,
) -> Result<Value, RpcFailure> {
    tokio::time::timeout(Duration::from_secs(30), exchange(transport, method, params))
        .await
        .map_err(|_| RpcFailure::Timeout)?
}

async fn exchange(
    transport: &Arc<Transport>,
    method: &str,
    params: Value,
) -> Result<Value, RpcFailure> {
    let serialized = serde_json::to_vec(&params).map_err(|_| invalid_bulk())?;
    if serialized.len() > LIMIT {
        return Err(RpcFailure::FrameLimit);
    }

    let reply = if serialized.len() <= MAX_FRAME_BYTES / 2 {
        transport
            .request("bulk.exec", json!({ "method": method, "params": params }))
            .await?
    } else {
        drop(params);
        let initial = transport
            .request(
                "bulk.open",
                json!({ "method": method, "size": serialized.len() }),
            )
            .await?;
        let mut upload = Transfer::from_reply(transport, &initial)?;
        for (index, chunk) in serialized.chunks(CHUNK).enumerate() {
            let offset = index * CHUNK;
            let progress = transport
                .request(
                    "bulk.write",
                    json!({
                        "id": upload.id(), "offset": offset, "data": STANDARD.encode(chunk),
                    }),
                )
                .await?;
            if progress["offset"].as_u64() != Some((offset + chunk.len()) as u64) {
                return Err(invalid_bulk());
            }
        }
        let response = transport
            .request("bulk.exec", json!({ "id": upload.id() }))
            .await?;
        // Successful execution consumes the upload. It may allocate a new
        // independent download handle for the result.
        upload.id.take();
        response
    };
    download(transport, reply).await
}

async fn download(transport: &Arc<Transport>, mut reply: Value) -> Result<Value, RpcFailure> {
    if let Some(result) = reply
        .as_object_mut()
        .and_then(|value| value.remove("result"))
    {
        return Ok(result);
    }
    let lease = Transfer::from_reply(transport, &reply)?;
    let bytes = reply["size"]
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .filter(|size| *size <= LIMIT && *size > 0)
        .ok_or_else(invalid_bulk)?;
    let mut body = Vec::with_capacity(bytes);
    while body.len() < bytes {
        let expected = (bytes - body.len()).min(CHUNK);
        let part = transport
            .request(
                "bulk.read",
                json!({ "id": lease.id(), "offset": body.len() }),
            )
            .await?;
        let encoded = part["data"].as_str().ok_or_else(invalid_bulk)?;
        if encoded.len() != expected.div_ceil(3) * 4 {
            return Err(invalid_bulk());
        }
        let chunk = STANDARD.decode(encoded).map_err(|_| invalid_bulk())?;
        if chunk.len() != expected {
            return Err(invalid_bulk());
        }
        body.extend(chunk);
    }
    serde_json::from_slice(&body).map_err(|_| invalid_bulk())
}

fn invalid_bulk() -> RpcFailure {
    RpcFailure::Remote(RpcError { code: -32012 })
}

struct Transfer {
    transport: Arc<Transport>,
    id: Option<String>,
}

impl Transfer {
    fn from_reply(transport: &Arc<Transport>, value: &Value) -> Result<Self, RpcFailure> {
        let id = value["id"]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid_bulk)?;
        Ok(Self {
            transport: Arc::clone(transport),
            id: Some(id.into()),
        })
    }

    fn id(&self) -> &str {
        self.id.as_deref().expect("active bulk transfer")
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        if let (Some(id), Ok(runtime)) = (self.id.take(), tokio::runtime::Handle::try_current()) {
            let transport = Arc::clone(&self.transport);
            runtime.spawn(async move {
                let _ = transport
                    .request_with_timeout(
                        "bulk.close",
                        json!({ "id": id }),
                        Duration::from_millis(250),
                    )
                    .await;
            });
        }
    }
}
