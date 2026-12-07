use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::{HostRouter, RELAY_VERSION};
use whalerein_hub::{util, Hub};
use whalerein_proto::{
    ErrorCode, HostRequest, OnlineStatus, PayloadPurpose, PayloadReference, RequestKind,
};

use super::HOST;

pub(super) async fn run(hub: Arc<Hub>, case: &str) -> Result<(), Box<dyn std::error::Error>> {
    let router = HostRouter::new(hub, HOST, HostIdentity::generate());
    match case {
        "legacy" => legacy(&router).await,
        "corrupt" => fetch(&router, false).await?,
        "truncated" => fetch(&router, true).await?,
        _ => return Err("unknown Host relay check".into()),
    }
    Ok(())
}

async fn legacy(router: &HostRouter) {
    for epoch in 0..RELAY_VERSION {
        let mut legacy = request(RequestKind::HostClients);
        legacy.relay_version = epoch;
        let reply = router.handle(legacy).await.expect("legacy rejection");
        assert_eq!(reply.status, OnlineStatus::Rejected as i32);
        assert_eq!(
            reply.error_code,
            ErrorCode::ProtocolVersionIncompatible as i32
        );
    }
    let valid = router
        .handle(request(RequestKind::HostClients))
        .await
        .expect("current epoch reply");
    assert_eq!(valid.status, OnlineStatus::Succeeded as i32);
}

async fn fetch(router: &HostRouter, truncated: bool) -> Result<(), Box<dyn std::error::Error>> {
    use sha2::{Digest, Sha256};

    let body = vec![7u8; 32];
    let digest = if truncated {
        Sha256::digest(&body).to_vec()
    } else {
        Sha256::digest([8u8; 32]).to_vec()
    };
    let bytes = body.len() as u64 + u64::from(truncated);
    let mut request = request(RequestKind::Query);
    request.body_reference = Some(PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        owner_node_id: "relay-fixture".into(),
        ciphertext_bytes: bytes,
        sha256: digest,
        expires_at_unix_ms: util::now_unix_ms() + 30_000,
        purpose: PayloadPurpose::Request as i32,
    });

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    router.set_access(AccessClient::new(format!(
        "http://{}",
        listener.local_addr()?
    )));
    let serve = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(5), serve_body(listener, body)).await?
    });
    let reply = router
        .handle(request)
        .await
        .expect("invalid reference rejection");
    serve.await??;
    assert_eq!(reply.status, OnlineStatus::Rejected as i32);
    assert_eq!(reply.error_code, ErrorCode::InvalidArgument as i32);
    let expected = if truncated {
        "referenced body length mismatch"
    } else {
        "referenced body digest mismatch"
    };
    assert_eq!(reply.error_message, expected);
    Ok(())
}

async fn serve_body(listener: TcpListener, body: Vec<u8>) -> io::Result<()> {
    let (mut stream, _) = listener.accept().await?;
    let mut headers = Vec::new();
    while headers.len() < 8192 && !headers.ends_with(b"\r\n\r\n") {
        headers.push(stream.read_u8().await?);
    }
    if !headers.starts_with(b"GET /v1/relay/objects/") || !headers.ends_with(b"\r\n\r\n") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid relay fixture request",
        ));
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.shutdown().await
}

fn request(kind: RequestKind) -> HostRequest {
    HostRequest {
        request_id: "relay-check".into(),
        host_id: HOST.into(),
        device_id: "relay-device".into(),
        protocol_version: whalerein_proto::PROTOCOL_VERSION,
        relay_version: RELAY_VERSION,
        kind: kind as i32,
        expires_at_unix_ms: util::now_unix_ms() + 30_000,
        ..Default::default()
    }
}
