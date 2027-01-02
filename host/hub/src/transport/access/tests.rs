use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

async fn serve_once(status: u16, body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut read = 0;
        loop {
            let count = stream.read(&mut buffer[read..]).await.unwrap();
            read += count;
            let text = String::from_utf8_lossy(&buffer[..read]).to_string();
            if let Some(header_end) = text.find("\r\n\r\n") {
                let length = text[..header_end]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if read >= header_end + 4 + length {
                    break;
                }
            }
        }
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let response = format!(
            "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        request
    });
    let url = format!("http://{address}");
    (url, tokio::spawn(async move { handle.await.unwrap() }))
}

async fn serve_raw_once(
    status: u16,
    body: &'static [u8],
) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut read = 0;
        loop {
            let count = stream.read(&mut buffer[read..]).await.unwrap();
            read += count;
            if String::from_utf8_lossy(&buffer[..read]).contains("\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let response = format!(
            "HTTP/1.1 {status} OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
        stream.shutdown().await.unwrap();
        request
    });
    let url = format!("http://{address}");
    (url, tokio::spawn(async move { handle.await.unwrap() }))
}

/// Stream a raw body with no content-length, so the client must enforce its
/// bound while reading instead of trusting an advertised size.
async fn serve_raw_until_eof(body: &'static [u8]) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut read = 0;
        loop {
            let count = stream.read(&mut buffer[read..]).await.unwrap();
            read += count;
            if String::from_utf8_lossy(&buffer[..read]).contains("\r\n\r\n") {
                break;
            }
        }
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        let response = "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\nconnection: close\r\n\r\n";
        stream.write_all(response.as_bytes()).await.unwrap();
        let _ = stream.write_all(body).await;
        let _ = stream.shutdown().await;
        request
    });
    let url = format!("http://{address}");
    (url, tokio::spawn(async move { handle.await.unwrap() }))
}

/// Accept requests and hold every connection open without sending a response.
async fn serve_hanging() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                let _ = stream.read(&mut buffer).await;
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            });
        }
    });
    (format!("http://{address}"), handle)
}

/// Send only response headers for a huge declared raw body. A bounded client
/// must reject the declared length without waiting for the body.
async fn serve_oversize_raw(content_length: usize) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = [0u8; 8192];
        let _ = stream.read(&mut buffer).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {content_length}\r\nconnection: close\r\n\r\n"
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
        // If a pre-fix client keeps reading, stream the claimed bytes so it
        // can observe the full unbounded body; a bounded client closes early.
        let chunk = [0x5au8; 64 * 1024];
        let mut remaining = content_length;
        while remaining > 0 {
            let count = remaining.min(chunk.len());
            if stream.write_all(&chunk[..count]).await.is_err() {
                break;
            }
            remaining -= count;
        }
        let _ = stream.shutdown().await;
    });
    (format!("http://{address}"), handle)
}

enum ScriptedResponse {
    Reply {
        status: u16,
        content_type: &'static str,
        body: String,
    },
    Hang,
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let count = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&buffer).to_string(),
            Ok(count) => count,
        };
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let content_length = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let total = header_end + content_length;
    while buffer.len() < total {
        let count = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        buffer.extend_from_slice(&chunk[..count]);
    }
    String::from_utf8_lossy(&buffer[..buffer.len().min(total)]).to_string()
}

/// Answer a fixed sequence of requests; `Hang` holds the connection open
/// without sending a response until the test aborts the server.
async fn serve_scripted(
    responses: Vec<ScriptedResponse>,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            requests.push(read_http_request(&mut stream).await);
            match response {
                ScriptedResponse::Reply {
                    status,
                    content_type,
                    body,
                } => {
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
                ScriptedResponse::Hang => {
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                }
            }
        }
        requests
    });
    (format!("http://{address}"), handle)
}

fn access_http_reservation() -> String {
    let object_id = "0123456789abcdef0123456789abcdef";
    serde_json::json!({
        "objectId": object_id,
        "ownerNodeId": "access-node-1",
        "uploadPath": format!("/v1/relay/objects/{object_id}/upload"),
    })
    .to_string()
}

fn s3_parts_reservation(part_bytes: usize, provider_url: &str) -> String {
    serde_json::json!({
        "objectId": "0123456789abcdef0123456789abcdef",
        "ownerNodeId": "access-node-1",
        "uploadParts": [{
            "partNumber": 1,
            "partBytes": part_bytes,
            "url": format!("{provider_url}/part"),
            "headers": [{"name": "x-test-header", "value": "1"}],
        }],
    })
    .to_string()
}

fn invitation_body(token: &str) -> String {
    format!(
        r#"{{"token":"{token}","hostId":"host-1","expiresAtUnixMs":99,"pairingUri":"whalerein://pair?token={token}"}}"#
    )
}

#[tokio::test]
async fn invitation_requests_are_signed_by_the_host_key() {
    let body = Box::leak(invitation_body("tok").into_boxed_str());
    let (url, captured) = serve_once(200, body).await;
    let identity = HostIdentity::generate();
    let invitation = AccessClient::new(url)
        .create_pairing_invitation("host-1", &identity)
        .await
        .unwrap();
    assert_eq!(invitation.token, "tok");
    assert_eq!(invitation.host_id, "host-1");
    assert_eq!(invitation.expires_at_unix_ms, 99);
    assert_eq!(invitation.pairing_uri, "whalerein://pair?token=tok");
    let debug = format!("{invitation:?}");
    assert!(!debug.contains("tok"));

    let request = captured.await.unwrap();
    assert!(request.starts_with("POST /v1/pairing/invitations"));
    let json_start = request.find("\r\n\r\n").unwrap() + 4;
    let value: serde_json::Value = serde_json::from_str(&request[json_start..]).unwrap();
    assert_eq!(value["hostId"], "host-1");
    let signed_at = value["signedAtUnixMs"].as_i64().unwrap();
    let message = format!("whalerein/v1/host-auth|invitation|host-1||{signed_at}");
    let signature = STANDARD
        .decode(value["signature"].as_str().unwrap())
        .unwrap();
    let pq = STANDARD
        .decode(value["pqSignature"].as_str().unwrap())
        .unwrap();
    verify_hybrid(&identity, message.as_bytes(), &[signature, pq].concat());
}

#[tokio::test]
async fn revocation_path_percent_encodes_routing_identifiers() {
    for (host_id, device_id, encoded_host, encoded_device) in [
        ("team?mac", "dev?1", "team%3Fmac", "dev%3F1"),
        ("team%20mac", "dev%201", "team%2520mac", "dev%25201"),
        ("team&mac", "dev&1", "team%26mac", "dev%261"),
        ("team;mac", "dev;1", "team%3Bmac", "dev%3B1"),
    ] {
        let (url, captured) = serve_once(200, "{}").await;
        AccessClient::new(url)
            .revoke_device(host_id, device_id, "grant-1", 1, &HostIdentity::generate())
            .await
            .unwrap();
        let request = captured.await.unwrap();
        let line = request.lines().next().unwrap_or_default();
        assert_eq!(
            line,
            format!("POST /v1/hosts/{encoded_host}/devices/{encoded_device}/revocation HTTP/1.1"),
            "raw routing identifiers were not encoded as one path segment"
        );
        assert!(
            !line.contains('?'),
            "encoded revocation request kept a query delimiter: {line}"
        );
    }
}

#[tokio::test]
async fn rejected_and_malformed_invitation_responses_are_typed() {
    let (url, captured) = serve_once(403, "{}").await;
    let error = AccessClient::new(url)
        .create_pairing_invitation("host-1", &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::Rejected { status: 403 }));
    let _ = captured.await;

    let (url, captured) = serve_once(
        200,
        r#"{"token":"t","hostId":"h","pairingUri":"u","expiresAtUnixMs":"123"}"#,
    )
    .await;
    let invitation = AccessClient::new(url)
        .create_pairing_invitation("host-1", &HostIdentity::generate())
        .await
        .unwrap();
    assert_eq!(invitation.expires_at_unix_ms, 123);
    let _ = captured.await;

    let (url, captured) = serve_once(200, r#"{"token":""}"#).await;
    let error = AccessClient::new(url)
        .create_pairing_invitation("host-1", &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::InvalidBody));
    let _ = captured.await;

    let (url, captured) = serve_once(200, r#"{"token":"t"}"#).await;
    let error = AccessClient::new(url)
        .create_pairing_invitation("host-1", &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::InvalidBody));
    let _ = captured.await;
}

#[test]
fn a_custom_ca_client_keeps_the_trimmed_access_origin() {
    let client = AccessClient::with_ca("https://access.example.test/", None);
    assert_eq!(client.base_url, "https://access.example.test");
    // The CA-aware constructor keeps the documented request budgets.
    assert_eq!(client.request_timeout, super::ACCESS_REQUEST_TIMEOUT);
}

#[tokio::test]
async fn an_unreachable_access_is_a_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let error = AccessClient::new(format!("http://{address}"))
        .create_pairing_invitation("host-1", &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::Transport(_)));
}

// A black-holed Access/provider must surface a bounded transport error. Without
// request timeouts, verify/delete/fence/fetch and reserve hang attachment opens,
// cleanup, revocation purges and request-body fetches indefinitely.
#[tokio::test]
async fn stalled_access_calls_time_out_instead_of_hanging_attachment_lifecycle() {
    let (url, server) = serve_hanging().await;
    let identity = HostIdentity::generate();
    let client = AccessClient::new(url).with_timeouts(
        std::time::Duration::from_millis(50),
        std::time::Duration::from_millis(50),
    );
    let object_id = "0123456789abcdef0123456789abcdef";
    let reference = whalerein_proto::PayloadReference {
        object_id: object_id.into(),
        ..Default::default()
    };
    let bound = std::time::Duration::from_secs(5);

    let error = tokio::time::timeout(
        bound,
        client.verify_attachment_object(object_id, "host-1", "device-1", "", &identity),
    )
    .await
    .expect("verify must time out instead of hanging")
    .expect_err("a stalled verify is not a valid outcome");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");

    let error = tokio::time::timeout(
        bound,
        client.delete_attachment_object(object_id, "host-1", "device-1", "", &identity),
    )
    .await
    .expect("delete must time out instead of hanging")
    .expect_err("a stalled delete is not success");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");

    let error = tokio::time::timeout(
        bound,
        client.fence_attachment_scope("host-1", "session-1", &identity),
    )
    .await
    .expect("fence must time out instead of hanging")
    .expect_err("a stalled fence is not success");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");

    let error = tokio::time::timeout(bound, client.fetch_relay_object(&reference, &identity))
        .await
        .expect("fetch must time out instead of hanging")
        .expect_err("a stalled fetch is not a body");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");

    let error = tokio::time::timeout(
        bound,
        client.upload_attachment_object(
            b"ciphertext",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "attachment-key",
            crate::util::now_unix_ms() + 60_000,
            &identity,
        ),
    )
    .await
    .expect("reserve must time out instead of hanging")
    .expect_err("a stalled reserve is not an object");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");

    let error = tokio::time::timeout(bound, client.create_pairing_invitation("host-1", &identity))
        .await
        .expect("pairing invitation must time out instead of hanging")
        .expect_err("a stalled invitation is not a valid invitation");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");

    server.abort();
}

#[tokio::test]
async fn stalled_upload_and_finish_calls_time_out() {
    let identity = HostIdentity::generate();
    let bound = std::time::Duration::from_secs(5);
    let short = std::time::Duration::from_millis(50);
    let now = crate::util::now_unix_ms();

    // Attachment file over access-http: reserve and raw upload succeed, finish
    // hangs.
    let (url, server) = serve_scripted(vec![
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: access_http_reservation(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "text/plain",
            body: String::new(),
        },
        ScriptedResponse::Hang,
    ])
    .await;
    let client = AccessClient::new(url).with_timeouts(short, short);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attachment.bin");
    let ciphertext = b"attachment-ciphertext";
    std::fs::write(&path, ciphertext).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let digest = {
        use sha2::Digest as _;
        sha2::Sha256::digest(ciphertext)
    };
    let error = tokio::time::timeout(
        bound,
        client.upload_attachment_file(
            &file,
            ciphertext.len() as u64,
            &digest,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "attachment-key",
            now + 60_000,
            "",
            &identity,
        ),
    )
    .await
    .expect("attachment finish must time out instead of hanging")
    .expect_err("a stalled finish is not a published attachment");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");
    server.abort();

    // Result object over access-http: reserve and raw upload succeed, finish
    // hangs.
    let (url, server) = serve_scripted(vec![
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: access_http_reservation(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "text/plain",
            body: String::new(),
        },
        ScriptedResponse::Hang,
    ])
    .await;
    let client = AccessClient::new(url).with_timeouts(short, short);
    let error = tokio::time::timeout(
        bound,
        client.upload_result_object(
            b"result-ciphertext",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "request-1",
            now + 60_000,
            1,
            "connection-1",
            &identity,
        ),
    )
    .await
    .expect("result finish must time out instead of hanging")
    .expect_err("a stalled finish is not a published result");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");
    server.abort();
}

#[tokio::test]
async fn stalled_provider_part_puts_time_out() {
    let identity = HostIdentity::generate();
    let bound = std::time::Duration::from_secs(5);
    let short = std::time::Duration::from_millis(50);
    let now = crate::util::now_unix_ms();

    // Attachment file S3 uploadParts: the reservation arrives and the provider
    // part PUT stalls.
    let (provider_url, provider) = serve_hanging().await;
    let ciphertext = b"attachment-ciphertext";
    let (url, server) = serve_scripted(vec![ScriptedResponse::Reply {
        status: 200,
        content_type: "application/json",
        body: s3_parts_reservation(ciphertext.len(), &provider_url),
    }])
    .await;
    let client = AccessClient::new(url).with_timeouts(short, short);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attachment.bin");
    std::fs::write(&path, ciphertext).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let digest = {
        use sha2::Digest as _;
        sha2::Sha256::digest(ciphertext)
    };
    let error = tokio::time::timeout(
        bound,
        client.upload_attachment_file(
            &file,
            ciphertext.len() as u64,
            &digest,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "attachment-key",
            now + 60_000,
            "",
            &identity,
        ),
    )
    .await
    .expect("attachment part PUT must time out instead of hanging")
    .expect_err("a stalled part PUT is not an attachment");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");
    provider.abort();
    server.abort();

    // Result object S3 uploadParts: same provider part PUT path via
    // upload_reserved_bytes.
    let (provider_url, provider) = serve_hanging().await;
    let payload = b"result-ciphertext";
    let (url, server) = serve_scripted(vec![ScriptedResponse::Reply {
        status: 200,
        content_type: "application/json",
        body: s3_parts_reservation(payload.len(), &provider_url),
    }])
    .await;
    let client = AccessClient::new(url).with_timeouts(short, short);
    let error = tokio::time::timeout(
        bound,
        client.upload_result_object(
            payload,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "request-1",
            now + 60_000,
            1,
            "connection-1",
            &identity,
        ),
    )
    .await
    .expect("result part PUT must time out instead of hanging")
    .expect_err("a stalled part PUT is not a result");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");
    provider.abort();
    server.abort();
}

#[tokio::test]
async fn stalled_s3_download_plan_provider_times_out() {
    let payload = b"plan-body".to_vec();
    let reference = download_reference(&payload, "access-node-1");
    let (provider_url, provider) = serve_hanging().await;
    let plan = serde_json::json!({
        "url": format!("{provider_url}/object"),
        "headers": [],
        "expiresAtUnixMs": (crate::util::now_unix_ms() + 60_000).to_string(),
        "ciphertextBytes": reference.ciphertext_bytes.to_string(),
        "sha256": STANDARD.encode(&reference.sha256),
        "ownerNodeId": reference.owner_node_id,
    })
    .to_string();
    let (url, server) = serve_scripted(vec![ScriptedResponse::Reply {
        status: 200,
        content_type: "application/json",
        body: plan,
    }])
    .await;
    let short = std::time::Duration::from_millis(50);
    let client = AccessClient::new(url)
        .with_timeouts(short, short)
        .with_plan_timeout(short);
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.fetch_relay_object(&reference, &HostIdentity::generate()),
    )
    .await
    .expect("S3 plan provider read must time out instead of hanging")
    .expect_err("a stalled provider is not ciphertext");
    assert!(matches!(error, AccessError::Transport(_)), "{error:?}");
    provider.abort();
    server.abort();
}

#[tokio::test]
async fn relay_objects_are_fetched_with_a_host_signature() {
    let (url, captured) = serve_raw_once(200, b"ciphertext-bytes").await;
    let identity = HostIdentity::generate();
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        ..Default::default()
    };
    let bytes = AccessClient::new(url)
        .fetch_relay_object(&reference, &identity)
        .await
        .unwrap();
    assert_eq!(bytes, b"ciphertext-bytes");
    let request = captured.await.unwrap();
    assert!(request.starts_with("GET /v1/relay/objects/0123456789abcdef0123456789abcdef"));
    let header = |name: &str| {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    let signed_at = header("WhaleRein-Host-Signed-At-Unix-Ms")
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let signature = header("WhaleRein-Host-Signature").unwrap();
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .unwrap();
    let message = format!(
        "whalerein/v1/host-auth|relay|object|6|0123456789abcdef0123456789abcdef|{signed_at}"
    );
    verify_hybrid(&identity, message.as_bytes(), &signature);
}

#[tokio::test]
async fn raw_fetch_is_bounded_by_the_declared_ciphertext_length() {
    // Declared 8 bytes, server offers 10: the raw read must stop at the
    // declared length instead of buffering the extra bytes first.
    let (url, captured) = serve_raw_once(200, b"0123456789").await;
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        ciphertext_bytes: 8,
        ..Default::default()
    };
    let error = match AccessClient::new(url)
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
    {
        Err(error) => error,
        Ok(bytes) => panic!(
            "raw fetch accepted {} bytes for a declared {} byte reference",
            bytes.len(),
            reference.ciphertext_bytes
        ),
    };
    assert!(
        matches!(error, AccessError::BodyTooLarge),
        "error = {error}"
    );
    let _ = captured.await;
}

#[tokio::test]
async fn raw_fetch_without_content_length_is_bounded_by_the_declared_length() {
    let (url, captured) = serve_raw_until_eof(b"0123456789").await;
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        ciphertext_bytes: 8,
        ..Default::default()
    };
    let error = match AccessClient::new(url)
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
    {
        Err(error) => error,
        Ok(bytes) => panic!(
            "raw fetch accepted {} streaming bytes for a declared {} byte reference",
            bytes.len(),
            reference.ciphertext_bytes
        ),
    };
    assert!(
        matches!(error, AccessError::BodyTooLarge),
        "error = {error}"
    );
    let _ = captured.await;
}

#[tokio::test]
async fn legacy_zero_length_raw_fetch_is_bounded_by_the_documented_cap() {
    let (url, server) = serve_oversize_raw(MAX_LEGACY_REFERENCED_BODY_BYTES + 1).await;
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        ..Default::default()
    };
    let error = match AccessClient::new(url)
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
    {
        Err(error) => error,
        Ok(bytes) => panic!(
            "legacy zero-length raw fetch returned {} bytes, cap {}",
            bytes.len(),
            MAX_LEGACY_REFERENCED_BODY_BYTES
        ),
    };
    assert!(
        matches!(error, AccessError::BodyTooLarge),
        "error = {error}"
    );
    server.abort();
}

fn download_reference(payload: &[u8], owner: &str) -> whalerein_proto::PayloadReference {
    use sha2::{Digest as _, Sha256};
    whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        owner_node_id: owner.into(),
        ciphertext_bytes: payload.len() as u64,
        sha256: Sha256::digest(payload).to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        purpose: whalerein_proto::PayloadPurpose::Request as i32,
    }
}

fn plan_value(
    address: std::net::SocketAddr,
    reference: &whalerein_proto::PayloadReference,
    headers: &[(&str, &str)],
) -> serde_json::Value {
    serde_json::json!({
        "url": format!("http://{address}/provider/object"),
        "headers": headers
            .iter()
            .map(|(name, value)| serde_json::json!({"name": name, "value": value}))
            .collect::<Vec<_>>(),
        "expiresAtUnixMs": (crate::util::now_unix_ms() + 60_000).to_string(),
        "ciphertextBytes": reference.ciphertext_bytes.to_string(),
        "sha256": STANDARD.encode(&reference.sha256),
        "ownerNodeId": reference.owner_node_id,
    })
}

/// Serve one S3 plan exchange: the first connection answers the plan that
/// matches `reference`, the second answers the provider object with
/// `provider_body` and its real content length.
async fn serve_plan_exchange(
    reference: &whalerein_proto::PayloadReference,
    provider_body: Vec<u8>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let plan = plan_value(address, reference, &[]).to_string();
    let server = tokio::spawn(async move {
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 64 * 1024];
            let mut read = 0;
            loop {
                let count = stream.read(&mut buffer[read..]).await.unwrap();
                read += count;
                if String::from_utf8_lossy(&buffer[..read]).contains("\r\n\r\n") {
                    break;
                }
            }
            let (content_type, body) = if index == 0 {
                ("application/json", plan.clone().into_bytes())
            } else {
                ("application/octet-stream", provider_body.clone())
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    (format!("http://{address}"), server)
}

#[tokio::test]
async fn s3_download_plan_is_followed_and_ciphertext_verified() {
    let payload = b"s3-plan-ciphertext".to_vec();
    let reference = download_reference(&payload, "access-node-1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let plan = plan_value(address, &reference, &[("x-provider-token", "signed-token")]).to_string();
    let server_payload = payload.clone();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 64 * 1024];
            let mut read = 0;
            loop {
                let count = stream.read(&mut buffer[read..]).await.unwrap();
                read += count;
                if String::from_utf8_lossy(&buffer[..read]).contains("\r\n\r\n") {
                    break;
                }
            }
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let (content_type, body) = if index == 0 {
                ("application/json", plan.clone().into_bytes())
            } else {
                ("application/octet-stream", server_payload.clone())
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let bytes = AccessClient::new(format!("http://{address}"))
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
        .unwrap();
    assert_eq!(bytes, payload);
    let requests = tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .expect("plan server completes")
        .unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].starts_with("GET /provider/object "));
    assert!(requests[1]
        .to_ascii_lowercase()
        .contains("x-provider-token: signed-token"));
}

#[tokio::test]
async fn download_plan_must_match_the_reference_before_contacting_the_provider() {
    let payload = b"plan-bytes".to_vec();
    let reference = download_reference(&payload, "access-node-1");
    let address = "127.0.0.1:1".parse().unwrap();
    let mut wrong_owner = plan_value(address, &reference, &[]);
    wrong_owner["ownerNodeId"] = "another-node".into();
    let mut wrong_digest = plan_value(address, &reference, &[]);
    wrong_digest["sha256"] = STANDARD.encode([0u8; 32]).into();
    let mut wrong_length = plan_value(address, &reference, &[]);
    wrong_length["ciphertextBytes"] = (reference.ciphertext_bytes + 1).to_string().into();
    let mut expired = plan_value(address, &reference, &[]);
    expired["expiresAtUnixMs"] = (crate::util::now_unix_ms() - 1).to_string().into();
    let framing = plan_value(address, &reference, &[("content-length", "10")]);
    for (name, plan) in [
        ("wrong owner", wrong_owner),
        ("wrong digest", wrong_digest),
        ("wrong length", wrong_length),
        ("expired", expired),
        ("framing header", framing),
    ] {
        let body: &'static str = Box::leak(plan.to_string().into_boxed_str());
        let (url, captured) = serve_once(200, body).await;
        let error = AccessClient::new(url)
            .fetch_relay_object(&reference, &HostIdentity::generate())
            .await
            .unwrap_err();
        assert!(
            matches!(error, AccessError::InvalidBody),
            "{name}: error = {error}"
        );
        let _ = captured.await;
    }
}

#[tokio::test]
async fn s3_download_plan_provider_bytes_are_digest_checked() {
    let payload = b"expected-ciphertext".to_vec();
    let reference = download_reference(&payload, "access-node-1");
    // Same length, different bytes: only the digest can reject this body.
    let tampered = vec![b'x'; payload.len()];
    let (url, server) = serve_plan_exchange(&reference, tampered).await;
    let error = AccessClient::new(url)
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(
        matches!(error, AccessError::BodyMismatch),
        "error = {error}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .expect("server completes")
        .unwrap();
}

#[tokio::test]
async fn s3_download_plan_provider_over_length_body_is_too_large() {
    let payload = b"01234567".to_vec();
    let reference = download_reference(&payload, "access-node-1");
    let (url, server) = serve_plan_exchange(&reference, b"0123456789".to_vec()).await;
    let error = AccessClient::new(url)
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(
        matches!(error, AccessError::BodyTooLarge),
        "error = {error}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .expect("server completes")
        .unwrap();
}

#[tokio::test]
async fn s3_download_plan_provider_short_body_is_a_body_mismatch() {
    let payload = b"0123456789abcdef".to_vec();
    let reference = download_reference(&payload, "access-node-1");
    let (url, server) = serve_plan_exchange(&reference, b"0123456789".to_vec()).await;
    let error = AccessClient::new(url)
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(
        matches!(error, AccessError::BodyMismatch),
        "error = {error}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .expect("server completes")
        .unwrap();
}

#[tokio::test]
async fn a_rejected_relay_fetch_is_typed() {
    let (url, captured) = serve_once(403, "{}").await;
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        ..Default::default()
    };
    let error = AccessClient::new(url)
        .fetch_relay_object(&reference, &HostIdentity::generate())
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::Rejected { status: 403 }));
    let _ = captured.await;
}

#[tokio::test]
async fn verify_attachment_object_uses_the_host_object_signature() {
    let identity = HostIdentity::generate();
    let (url, captured) = serve_once(204, "").await;
    let outcome = AccessClient::new(url)
        .verify_attachment_object(
            "0123456789abcdef0123456789abcdef",
            "host-1",
            "device-1",
            "trace-1",
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(outcome, super::VerifyOutcome::Found);
    let request = captured.await.unwrap();
    assert!(request.starts_with("POST /v1/relay/objects/0123456789abcdef0123456789abcdef/verify "));
    let header = |name: &str| {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    assert_eq!(header("WhaleRein-Relay-Epoch").as_deref(), Some("6"));
    assert_eq!(header("WhaleRein-Host-Id").as_deref(), Some("host-1"));
    assert_eq!(header("WhaleRein-Device-Id").as_deref(), Some("device-1"));
    assert_eq!(header("x-whalerein-trace-id").as_deref(), Some("trace-1"));
    let signed_at = header("WhaleRein-Host-Signed-At-Unix-Ms")
        .unwrap()
        .parse::<i64>()
        .unwrap();
    let signature = header("WhaleRein-Host-Signature").unwrap();
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .unwrap();
    let message = format!(
        "whalerein/v1/host-auth|relay|object|6|0123456789abcdef0123456789abcdef|{signed_at}"
    );
    verify_hybrid(&identity, message.as_bytes(), &signature);
}

#[tokio::test]
async fn verify_attachment_object_distinguishes_missing_and_rejected() {
    let (url, captured) = serve_once(404, "{}").await;
    let outcome = AccessClient::new(url)
        .verify_attachment_object(
            "0123456789abcdef0123456789abcdef",
            "host-1",
            "device-1",
            "trace-1",
            &HostIdentity::generate(),
        )
        .await
        .unwrap();
    assert_eq!(outcome, super::VerifyOutcome::Missing);
    let _ = captured.await;

    let (url, captured) = serve_once(503, "{}").await;
    let error = AccessClient::new(url)
        .verify_attachment_object(
            "0123456789abcdef0123456789abcdef",
            "host-1",
            "device-1",
            "trace-1",
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::Rejected { status: 503 }));
    let _ = captured.await;
}

#[tokio::test]
async fn attachment_reserve_sends_the_conversation_scope_header_and_field() {
    use std::io::Write as _;
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(b"hello").unwrap();
    let (url, captured) = serve_once(
        200,
        r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#,
    )
    .await;
    let _ = AccessClient::new(url)
        .upload_attachment_file(
            file.as_file(),
            5,
            &[3u8; 32],
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            "trace-1",
            &HostIdentity::generate(),
        )
        .await;
    let request = captured.await.unwrap();
    assert!(
        request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("WhaleRein-Attachment-Scope: session-1")),
        "reserve must carry the conversation scope header: {request}"
    );
    assert!(
        request
            .lines()
            .any(|line| line.eq_ignore_ascii_case("x-whalerein-trace-id: trace-1")),
        "reserve must propagate the Host trace id: {request}"
    );
    let body = request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(value["attachmentScope"], "session-1");
}

#[tokio::test]
async fn fence_request_carries_epoch_scope_and_a_host_signature() {
    let identity = HostIdentity::generate();
    let (url, captured) = serve_once(200, "").await;
    AccessClient::new(url)
        .fence_attachment_scope("host-1", "session-1", &identity)
        .await
        .unwrap();
    let request = captured.await.unwrap();
    assert!(request.starts_with("POST /v1/relay/attachments/fence "));
    let header = |name: &str| {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    assert_eq!(header("WhaleRein-Relay-Epoch").as_deref(), Some("6"));
    assert_eq!(header("WhaleRein-Host-Id").as_deref(), Some("host-1"));
    let body = request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(value["host_id"], "host-1");
    assert_eq!(value["scope"], "session-1");
    assert!(value.get("hostId").is_none());
    let signed_at = value["signed_at_unix_ms"].as_i64().unwrap();
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value["signature"].as_str().unwrap())
        .unwrap();
    let message = format!("whalerein/v1/host-auth|relay|fence|host-1|session-1|{signed_at}");
    verify_hybrid(&identity, message.as_bytes(), &signature);
}

#[tokio::test]
async fn delete_and_fence_tolerate_an_older_access_deployment() {
    let (url, captured) = serve_once(404, "{}").await;
    AccessClient::new(url)
        .delete_attachment_object(
            "0123456789abcdef0123456789abcdef",
            "host-1",
            "device-1",
            "trace-1",
            &HostIdentity::generate(),
        )
        .await
        .unwrap();
    let _ = captured.await;

    let (url, captured) = serve_once(404, "{}").await;
    AccessClient::new(url)
        .fence_attachment_scope("host-1", "session-1", &HostIdentity::generate())
        .await
        .unwrap();
    let _ = captured.await;
}

#[tokio::test]
async fn failed_attachment_part_upload_aborts_the_reservation() {
    let identity = HostIdentity::generate();
    let ciphertext = b"attachment-ciphertext";
    let (provider_url, provider) = serve_once(500, "{}").await;
    let (url, server) = serve_scripted(vec![
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: s3_parts_reservation(ciphertext.len(), &provider_url),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: "{}".to_string(),
        },
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attachment.bin");
    std::fs::write(&path, ciphertext).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let digest = {
        use sha2::Digest as _;
        sha2::Sha256::digest(ciphertext)
    };
    let error = AccessClient::new(url)
        .with_timeouts(
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(500),
        )
        .upload_attachment_file(
            &file,
            ciphertext.len() as u64,
            &digest,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "attachment-key",
            crate::util::now_unix_ms() + 60_000,
            "trace-1",
            &identity,
        )
        .await
        .expect_err("a failed part upload is not a published attachment");
    assert!(
        matches!(error, AccessError::Rejected { status: 500 }),
        "{error:?}"
    );
    let requests = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the abort request must reach Access")
        .expect("access fixture");
    provider.await.unwrap();
    assert_eq!(requests.len(), 2, "reserve and abort: {requests:?}");
    assert!(requests[0].starts_with("POST /v1/relay/objects "));
    assert_attachment_abort(&requests[1], &identity);
}

#[tokio::test]
async fn failed_attachment_finish_aborts_the_reservation() {
    let identity = HostIdentity::generate();
    let ciphertext = b"attachment-ciphertext";
    let (url, server) = serve_scripted(vec![
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: access_http_reservation(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "text/plain",
            body: String::new(),
        },
        ScriptedResponse::Reply {
            status: 503,
            content_type: "application/json",
            body: "{}".to_string(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: "{}".to_string(),
        },
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attachment.bin");
    std::fs::write(&path, ciphertext).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let digest = {
        use sha2::Digest as _;
        sha2::Sha256::digest(ciphertext)
    };
    let error = AccessClient::new(url)
        .with_timeouts(
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(500),
        )
        .upload_attachment_file(
            &file,
            ciphertext.len() as u64,
            &digest,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "attachment-key",
            crate::util::now_unix_ms() + 60_000,
            "trace-1",
            &identity,
        )
        .await
        .expect_err("a failed finish is not a published attachment");
    assert!(
        matches!(error, AccessError::Rejected { status: 503 }),
        "{error:?}"
    );
    let requests = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the abort request must reach Access")
        .expect("access fixture");
    assert_eq!(
        requests.len(),
        4,
        "reserve, upload, finish and abort: {requests:?}"
    );
    assert_attachment_abort(&requests[3], &identity);
}

#[tokio::test]
async fn cancelled_attachment_upload_releases_the_reservation() {
    let identity = HostIdentity::generate();
    let ciphertext = b"attachment-ciphertext";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let object_id = "0123456789abcdef0123456789abcdef";
    let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tx = requests_tx.clone();
            tokio::spawn(async move {
                let request = read_http_request(&mut stream).await;
                let first_line = request.lines().next().unwrap_or_default();
                let response = if first_line.starts_with("POST /v1/relay/objects ") {
                    let body = access_http_reservation();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line
                    .starts_with(&format!("PUT /v1/relay/objects/{object_id}/upload "))
                {
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                } else if first_line
                    .starts_with(&format!("POST /v1/relay/objects/{object_id}/finish "))
                {
                    // Record the in-flight Finish, then hold the connection open
                    // so the test can cancel the upload while it is awaiting the
                    // response.
                    let _ = tx.send(request);
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    return;
                } else if first_line.starts_with(&format!("DELETE /v1/relay/objects/{object_id} "))
                {
                    let _ = tx.send(request.clone());
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attachment.bin");
    std::fs::write(&path, ciphertext).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let digest = {
        use sha2::Digest as _;
        sha2::Sha256::digest(ciphertext)
    };
    let upload_identity = identity.clone();
    let task = tokio::spawn(async move {
        AccessClient::new(format!("http://{address}"))
            .upload_attachment_file(
                &file,
                ciphertext.len() as u64,
                &digest,
                "host-1",
                "device-1",
                "session-1",
                "channel-1",
                "attachment-key",
                crate::util::now_unix_ms() + 60_000,
                "trace-1",
                &upload_identity,
            )
            .await
    });
    let mut finish_seen = false;
    while let Some(request) = requests_rx.recv().await {
        if request.starts_with(&format!("POST /v1/relay/objects/{object_id}/finish ")) {
            finish_seen = true;
            break;
        }
    }
    assert!(
        finish_seen,
        "the upload must reach Finish before cancellation"
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    let delete = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(request) = requests_rx.recv().await {
            if request.starts_with(&format!("DELETE /v1/relay/objects/{object_id} ")) {
                return request;
            }
        }
        panic!("the abort request must reach Access");
    })
    .await
    .expect("a cancelled upload must release its reservation");
    assert_attachment_abort(&delete, &identity);
    server.abort();
}

#[tokio::test]
async fn published_attachment_disarms_the_abort_guard() {
    let identity = HostIdentity::generate();
    let ciphertext = b"attachment-ciphertext";
    let (url, server) = serve_scripted(vec![
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: access_http_reservation(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "text/plain",
            body: String::new(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: "{}".to_string(),
        },
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attachment.bin");
    std::fs::write(&path, ciphertext).unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let digest = {
        use sha2::Digest as _;
        sha2::Sha256::digest(ciphertext)
    };
    let reference = AccessClient::new(url)
        .with_timeouts(
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(500),
        )
        .upload_attachment_file(
            &file,
            ciphertext.len() as u64,
            &digest,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "attachment-key",
            crate::util::now_unix_ms() + 60_000,
            "trace-1",
            &identity,
        )
        .await
        .expect("a completed finish publishes the attachment");
    assert_eq!(reference.object_id, "0123456789abcdef0123456789abcdef");
    let requests = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the fixture has answered every request")
        .expect("access fixture");
    assert_eq!(
        requests.len(),
        3,
        "a published object must not be deleted: {requests:?}"
    );
}

#[tokio::test]
async fn result_objects_are_reserved_uploaded_and_finished() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response = match index {
                0 => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":1024,"expiresAtUnixMs":"99"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                1 => "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string(),
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let identity = HostIdentity::generate();
    let reference = AccessClient::new(format!("http://{address}"))
        .upload_result_object(
            b"sealed-result",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "request-1",
            crate::util::now_unix_ms() + 60_000,
            0,
            "",
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(reference.object_id, "0123456789abcdef0123456789abcdef");
    assert_eq!(reference.ciphertext_bytes, 13);
    assert_eq!(reference.sha256.len(), 32);
    assert_eq!(
        reference.purpose,
        whalerein_proto::PayloadPurpose::Result as i32
    );
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("POST /v1/relay/objects"));
    assert!(requests[1].starts_with("PUT /v1/relay/objects/0123456789abcdef0123456789abcdef"));
    assert!(
        requests[2].starts_with("POST /v1/relay/objects/0123456789abcdef0123456789abcdef/finish")
    );
}

#[tokio::test]
async fn bug79_upload_result_object_aborts_reservation_on_put_failure() {
    let identity = HostIdentity::generate();
    let object_id = "0123456789abcdef0123456789abcdef";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tx = requests_tx.clone();
            tokio::spawn(async move {
                let request = read_http_request(&mut stream).await;
                let first_line = request.lines().next().unwrap_or_default().to_string();
                let _ = tx.send(request);
                let response = if first_line.starts_with("POST /v1/relay/objects ") {
                    let body = access_http_reservation();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line
                    .starts_with(&format!("PUT /v1/relay/objects/{object_id}/upload "))
                {
                    "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                } else if first_line.starts_with(&format!("DELETE /v1/relay/objects/{object_id} "))
                {
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let err = AccessClient::new(format!("http://{address}"))
        .upload_result_object(
            b"sealed-result",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "request-1",
            crate::util::now_unix_ms() + 60_000,
            0,
            "",
            &identity,
        )
        .await
        .expect_err("PUT 500 must fail upload_result_object");
    assert!(matches!(err, AccessError::Rejected { status: 500 }));

    let delete = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(request) = requests_rx.recv().await {
            if request.starts_with(&format!("DELETE /v1/relay/objects/{object_id} ")) {
                return request;
            }
        }
        panic!("DELETE abort request never arrived");
    })
    .await
    .expect("failed PUT in upload_result_object must abort the reserved relay object");
    assert_relay_object_abort(&delete, &identity);
    server.abort();
}

#[tokio::test]
async fn bug79_upload_result_object_aborts_reservation_on_finish_failure() {
    let identity = HostIdentity::generate();
    let object_id = "0123456789abcdef0123456789abcdef";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tx = requests_tx.clone();
            tokio::spawn(async move {
                let request = read_http_request(&mut stream).await;
                let first_line = request.lines().next().unwrap_or_default().to_string();
                let _ = tx.send(request);
                let response = if first_line.starts_with("POST /v1/relay/objects ") {
                    let body = access_http_reservation();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line
                    .starts_with(&format!("PUT /v1/relay/objects/{object_id}/upload "))
                {
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                } else if first_line
                    .starts_with(&format!("POST /v1/relay/objects/{object_id}/finish "))
                {
                    "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                } else if first_line.starts_with(&format!("DELETE /v1/relay/objects/{object_id} "))
                {
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let err = AccessClient::new(format!("http://{address}"))
        .upload_result_object(
            b"sealed-result",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "request-1",
            crate::util::now_unix_ms() + 60_000,
            0,
            "",
            &identity,
        )
        .await
        .expect_err("finish 500 must fail upload_result_object");
    assert!(matches!(err, AccessError::Rejected { status: 500 }));

    let delete = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(request) = requests_rx.recv().await {
            if request.starts_with(&format!("DELETE /v1/relay/objects/{object_id} ")) {
                return request;
            }
        }
        panic!("DELETE abort request never arrived");
    })
    .await
    .expect("failed finish in upload_result_object must abort the reserved relay object");
    assert_relay_object_abort(&delete, &identity);
    server.abort();
}

#[tokio::test]
async fn bug79_cancelled_upload_result_object_aborts_reservation() {
    let identity = HostIdentity::generate();
    let object_id = "0123456789abcdef0123456789abcdef";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tx = requests_tx.clone();
            tokio::spawn(async move {
                let request = read_http_request(&mut stream).await;
                let first_line = request.lines().next().unwrap_or_default().to_string();
                let response = if first_line.starts_with("POST /v1/relay/objects ") {
                    let body = access_http_reservation();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line
                    .starts_with(&format!("PUT /v1/relay/objects/{object_id}/upload "))
                {
                    let _ = tx.send(request);
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    return;
                } else if first_line.starts_with(&format!("DELETE /v1/relay/objects/{object_id} "))
                {
                    let _ = tx.send(request);
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let upload_identity = identity.clone();
    let task = tokio::spawn(async move {
        AccessClient::new(format!("http://{address}"))
            .upload_result_object(
                b"sealed-result",
                "host-1",
                "device-1",
                "session-1",
                "channel-1",
                "request-1",
                crate::util::now_unix_ms() + 60_000,
                0,
                "",
                &upload_identity,
            )
            .await
    });

    let mut put_seen = false;
    while let Some(request) = requests_rx.recv().await {
        if request.starts_with(&format!("PUT /v1/relay/objects/{object_id}/upload ")) {
            put_seen = true;
            break;
        }
    }
    assert!(
        put_seen,
        "upload_result_object must reach PUT before cancellation"
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    let delete = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(request) = requests_rx.recv().await {
            if request.starts_with(&format!("DELETE /v1/relay/objects/{object_id} ")) {
                return request;
            }
        }
        panic!("DELETE abort request never arrived");
    })
    .await
    .expect("cancelled upload_result_object must abort the reserved relay object");
    assert_relay_object_abort(&delete, &identity);
    server.abort();
}

#[tokio::test]
async fn bug79_published_result_object_does_not_abort_reservation() {
    let identity = HostIdentity::generate();
    let (url, server) = serve_scripted(vec![
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: access_http_reservation(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "text/plain",
            body: String::new(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: "{}".to_string(),
        },
    ])
    .await;

    let reference = AccessClient::new(url)
        .with_timeouts(
            std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(500),
        )
        .upload_result_object(
            b"sealed-result",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "request-1",
            crate::util::now_unix_ms() + 60_000,
            0,
            "",
            &identity,
        )
        .await
        .expect("a completed finish publishes the result object");
    assert_eq!(reference.object_id, "0123456789abcdef0123456789abcdef");
    let requests = tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("the fixture has answered every request")
        .expect("access fixture");
    assert_eq!(
        requests.len(),
        3,
        "a published result object must not be deleted: {requests:?}"
    );
}

#[tokio::test]
async fn bug79_upload_attachment_object_aborts_reservation_on_put_failure() {
    let identity = HostIdentity::generate();
    let object_id = "0123456789abcdef0123456789abcdef";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tx = requests_tx.clone();
            tokio::spawn(async move {
                let request = read_http_request(&mut stream).await;
                let first_line = request.lines().next().unwrap_or_default().to_string();
                let _ = tx.send(request);
                let response = if first_line.starts_with("POST /v1/relay/objects ") {
                    let body = access_http_reservation();
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line
                    .starts_with(&format!("PUT /v1/relay/objects/{object_id}/upload "))
                {
                    "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                } else if first_line.starts_with(&format!("DELETE /v1/relay/objects/{object_id} "))
                {
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                } else {
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    let err = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed-attachment",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &identity,
        )
        .await
        .expect_err("PUT 500 must fail upload_attachment_object");
    assert!(matches!(err, AccessError::Rejected { status: 500 }));

    let delete = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(request) = requests_rx.recv().await {
            if request.starts_with(&format!("DELETE /v1/relay/objects/{object_id} ")) {
                return request;
            }
        }
        panic!("DELETE abort request never arrived");
    })
    .await
    .expect("failed PUT in upload_attachment_object must abort the reserved relay object");
    assert_relay_object_abort(&delete, &identity);
    server.abort();
}

fn assert_relay_object_abort(request: &str, identity: &HostIdentity) {
    let object_id = "0123456789abcdef0123456789abcdef";
    assert!(
        request.starts_with(&format!("DELETE /v1/relay/objects/{object_id} ")),
        "the abort must delete the reserved object: {request}"
    );
    let header = |name: &str| {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    assert_eq!(header("WhaleRein-Relay-Epoch").as_deref(), Some("6"));
    assert_eq!(header("WhaleRein-Host-Id").as_deref(), Some("host-1"));
    assert_eq!(header("WhaleRein-Device-Id").as_deref(), Some("device-1"));
    let signed_at = header("WhaleRein-Host-Signed-At-Unix-Ms")
        .expect("abort signature timestamp")
        .parse::<i64>()
        .expect("abort signature timestamp is numeric");
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            header("WhaleRein-Host-Signature")
                .expect("abort signature")
                .as_bytes(),
        )
        .expect("abort signature is base64url");
    let message = format!("whalerein/v1/host-auth|relay|object|6|{object_id}|{signed_at}");
    verify_hybrid(identity, message.as_bytes(), &signature);
}

#[tokio::test]
async fn result_objects_upload_s3_parts() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let part_url = format!("http://{address}/part/1");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response = match index {
                0 => {
                    let body = format!(
                        r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","maxBytes":13,"expiresAtUnixMs":"99","uploadParts":[{{"partNumber":1,"partBytes":13,"md5":"x","url":"{part_url}","headers":[{{"name":"content-md5","value":"x"}}]}}]}}"#
                    );
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                1 => "HTTP/1.1 200 OK\r\netag: \"etag-1\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let identity = HostIdentity::generate();
    let reference = AccessClient::new(format!("http://{address}"))
        .upload_result_object(
            b"sealed-result",
            "host-1",
            "device-1",
            "",
            "channel-1",
            "request-1",
            crate::util::now_unix_ms() + 60_000,
            0,
            "",
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(reference.object_id, "0123456789abcdef0123456789abcdef");
    assert_eq!(reference.ciphertext_bytes, 13);
    assert_eq!(
        reference.purpose,
        whalerein_proto::PayloadPurpose::Result as i32
    );
    let requests = server.await.unwrap();
    assert!(requests[0].starts_with("POST /v1/relay/objects"));
    assert!(requests[0].contains("\"partIntents\":[{\"md5\":"));
    assert!(requests[1].starts_with("PUT /part/1"));
    assert!(requests[1].to_ascii_lowercase().contains("content-md5: x"));
    assert!(!requests[1]
        .to_ascii_lowercase()
        .contains("whalerein-host-signature"));
    assert!(
        requests[2].starts_with("POST /v1/relay/objects/0123456789abcdef0123456789abcdef/finish")
    );
    assert!(requests[2].contains("\"completedParts\":[{\"etag\":\"\\\"etag-1\\\"\""));
}

#[tokio::test]
async fn result_objects_upload_over_http_after_manifest_refusal() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..4 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response = match index {
                0 => "HTTP/1.1 409 Conflict\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string(),
                1 => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":1024,"expiresAtUnixMs":"99"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                2 => "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string(),
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let identity = HostIdentity::generate();
    let reference = AccessClient::new(format!("http://{address}"))
        .upload_result_object(
            b"sealed-result",
            "host-1",
            "device-1",
            "",
            "channel-1",
            "request-1",
            crate::util::now_unix_ms() + 60_000,
            0,
            "",
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(
        reference.purpose,
        whalerein_proto::PayloadPurpose::Result as i32
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].contains("\"partIntents\":[{\"md5\":"));
    assert!(requests[1].contains("\"partIntents\":[]"));
    assert!(requests[2].starts_with("PUT /v1/relay/objects/0123456789abcdef0123456789abcdef"));
    assert!(
        requests[3].starts_with("POST /v1/relay/objects/0123456789abcdef0123456789abcdef/finish")
    );
}

#[tokio::test]
async fn access_invitation_uses_only_the_host_proof() {
    let (url, captured) = serve_once(
        200,
        r#"{"token":"t","hostId":"h","pairingUri":"u","expiresAtUnixMs":"1"}"#,
    )
    .await;
    AccessClient::new(url)
        .create_pairing_invitation("host-1", &HostIdentity::generate())
        .await
        .unwrap();
    let request = captured.await.unwrap();
    assert!(!request.to_ascii_lowercase().contains("authorization:"));
    assert!(request.contains("\"signature\""));
}

#[tokio::test]
async fn attachment_objects_upload_over_http_after_manifest_refusal() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..4 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response = match index {
                0 => "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string(),
                1 => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":1024,"expiresAtUnixMs":"99"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                2 => "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string(),
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let identity = HostIdentity::generate();
    let reference = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(
        reference.purpose,
        whalerein_proto::PayloadPurpose::AttachmentPart as i32
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].contains("PAYLOAD_PURPOSE_ATTACHMENT_PART"));
    assert!(requests[0].contains("part-1"));
    assert!(requests[1].contains("PAYLOAD_PURPOSE_ATTACHMENT_PART"));
}

async fn serve_reserve_refusal(status: u16) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 65536];
        let read = stream.read(&mut buffer).await.unwrap();
        requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
        let response =
            format!("HTTP/1.1 {status} Refused\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
        // A wrong manifest-less retry is absorbed here so the test can both
        // fail on the returned status and report how many requests were sent.
        if let Ok(Ok((mut stream, _))) =
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept()).await
        {
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response =
                "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    (format!("http://{address}"), server)
}

#[tokio::test]
async fn attachment_object_reserve_refusal_is_not_masked_by_a_manifest_retry() {
    let (url, server) = serve_reserve_refusal(429).await;
    let error = AccessClient::new(url)
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AccessError::Rejected { status: 429 }),
        "error = {error}"
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn attachment_file_reserve_refusal_is_not_masked_by_a_manifest_retry() {
    use sha2::{Digest as _, Sha256};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("attachment.ciphertext");
    std::fs::write(&path, b"sealed").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let digest = Sha256::digest(b"sealed").to_vec();
    let (url, server) = serve_reserve_refusal(503).await;
    let error = AccessClient::new(url)
        .upload_attachment_file(
            &file,
            6,
            &digest,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            "",
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, AccessError::Rejected { status: 503 }),
        "error = {error}"
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn attachment_objects_upload_s3_parts() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let part_url = format!("http://{address}/part/1");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response = match index {
                0 => {
                    let body = format!(
                        r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","maxBytes":6,"expiresAtUnixMs":"99","uploadParts":[{{"partNumber":1,"partBytes":6,"md5":"x","url":"{part_url}","headers":[{{"name":"content-md5","value":"x"}}]}}]}}"#
                    );
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                1 => "HTTP/1.1 200 OK\r\netag: \"etag-1\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let identity = HostIdentity::generate();
    let reference = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(reference.ciphertext_bytes, 6);
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].starts_with("PUT /part/1"));
    assert!(requests[2].contains("etag-1"));
}

#[tokio::test]
async fn attachment_objects_upload_s3_parts_with_protojson_string_fields() {
    // protojson encodes uint64 fields as JSON strings. Access uses protojson, so
    // the S3 manifest parser must accept string part numbers and part bytes; the
    // provider ETag stays quoted end to end.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let part_url = format!("http://{address}/part/1");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response = match index {
                0 => {
                    let body = format!(
                        r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","maxBytes":"6","expiresAtUnixMs":"99","uploadParts":[{{"partNumber":"1","partBytes":"6","md5":"x","url":"{part_url}","headers":[{{"name":"content-md5","value":"x"}}]}}]}}"#
                    );
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                1 => "HTTP/1.1 200 OK\r\netag: \"etag-1\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let identity = HostIdentity::generate();
    let reference = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(reference.ciphertext_bytes, 6);
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].starts_with("PUT /part/1"));
    assert!(requests[2].contains(r#""partNumber":1"#));
    assert!(requests[2].contains(r#""partBytes":6"#));
    assert!(requests[2].contains(r#""etag":"\"etag-1\"""#));
}

#[tokio::test]
async fn attachment_object_upload_rejects_missing_routing() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 65536];
        let _ = stream.read(&mut buffer).await.unwrap();
        let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access"}"#;
        let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });
    let error = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::InvalidBody));
}

#[tokio::test]
async fn attachment_object_upload_reports_a_failed_upload() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let _ = stream.read(&mut buffer).await.unwrap();
            let response = if index == 0 {
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef"}"#;
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else {
                "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    let error = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::Rejected { status: 500 }));
}

#[tokio::test]
async fn attachment_object_upload_reports_reserve_and_finish_failures() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let _ = stream.read(&mut buffer).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    let error = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::Rejected { status: 503 }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for index in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let _ = stream.read(&mut buffer).await.unwrap();
            let response = match index {
                0 => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                1 => "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                _ => "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    let error = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::Rejected { status: 500 }));
}

#[tokio::test]
async fn attachment_object_upload_requires_a_part_etag() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let part_url = format!("http://{address}/part/1");
    tokio::spawn(async move {
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let _ = stream.read(&mut buffer).await.unwrap();
            let response = if index == 0 {
                let body = format!(
                    r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadParts":[{{"partNumber":1,"partBytes":6,"md5":"x","url":"{part_url}"}}]}}"#
                );
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    let error = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::InvalidBody));
}

#[tokio::test]
async fn attachment_object_upload_rejects_a_short_part_manifest() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let part_url = format!("http://{address}/part/1");
    tokio::spawn(async move {
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let _ = stream.read(&mut buffer).await.unwrap();
            let response = if index == 0 {
                let body = format!(
                    r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadParts":[{{"partNumber":1,"partBytes":5,"md5":"x","url":"{part_url}"}}]}}"#
                );
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else {
                "HTTP/1.1 200 OK\r\netag: \"e\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    let error = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            crate::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, AccessError::InvalidBody));
}

fn verify_hybrid(identity: &HostIdentity, message: &[u8], proof: &[u8]) {
    let public =
        whalerein_crypto::HybridPublicKey::try_from(identity.public_key().as_slice()).unwrap();
    let signature = whalerein_crypto::HybridSignature::try_from(proof).unwrap();
    public.verify(message, &signature).unwrap();
}

fn assert_attachment_abort(request: &str, identity: &HostIdentity) {
    let object_id = "0123456789abcdef0123456789abcdef";
    assert!(
        request.starts_with(&format!("DELETE /v1/relay/objects/{object_id} ")),
        "the abort must delete the reserved object: {request}"
    );
    let header = |name: &str| {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    };
    assert_eq!(header("WhaleRein-Relay-Epoch").as_deref(), Some("6"));
    assert_eq!(header("WhaleRein-Host-Id").as_deref(), Some("host-1"));
    assert_eq!(header("WhaleRein-Device-Id").as_deref(), Some("device-1"));
    assert_eq!(header("x-whalerein-trace-id").as_deref(), Some("trace-1"));
    let signed_at = header("WhaleRein-Host-Signed-At-Unix-Ms")
        .expect("abort signature timestamp")
        .parse::<i64>()
        .expect("abort signature timestamp is numeric");
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(
            header("WhaleRein-Host-Signature")
                .expect("abort signature")
                .as_bytes(),
        )
        .expect("abort signature is base64url");
    let message = format!("whalerein/v1/host-auth|relay|object|6|{object_id}|{signed_at}");
    verify_hybrid(identity, message.as_bytes(), &signature);
}

/// The transfer bound is the Host-side upload budget, not the control-plane
/// request bound. `docs/deploy.md` documents `upload_timeout` as 2 min and
/// `proto/v1/transport_profiles.json` advertises `transferTimeoutMs` 120000.
#[test]
fn access_transfer_timeout_matches_documented_upload_budget() {
    assert_eq!(
        ACCESS_TRANSFER_TIMEOUT,
        std::time::Duration::from_secs(120),
        "Host upload transfer bound must match the documented 2 min upload_timeout"
    );
    assert_eq!(
        ACCESS_REQUEST_TIMEOUT,
        std::time::Duration::from_secs(10),
        "control-plane request bound stays separate and unchanged"
    );
}

#[tokio::test]
async fn relay_upload_recovers_when_access_switches_from_http_to_s3() {
    let payload = b"ciphertext-body";
    let provider_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider_addr = provider_listener.local_addr().unwrap();
    let provider_url = format!("http://{provider_addr}");
    let provider_task = tokio::spawn(async move {
        let (mut stream, _) = provider_listener.accept().await.unwrap();
        let _req = read_http_request(&mut stream).await;
        let response =
            "HTTP/1.1 200 OK\r\netag: \"etag-1\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });

    // Scripted Access server:
    // Upload 1 (access-http):
    //   1. Reserve with partIntents -> 409 Conflict (access-http rejects S3 manifest)
    //   2. Reserve without partIntents -> 200 access-http reservation (caches RESERVE_MODE_HTTP)
    //   3. PUT /upload -> 204
    //   4. POST /finish -> 200
    // Upload 2 (Access switched to S3):
    //   5. Reserve without partIntents (cached HTTP) -> 409 Conflict (S3 requires partIntents)
    //   6. Reserve with partIntents (auto retry) -> 200 S3 reservation (updates cache to RESERVE_MODE_S3)
    //   7. POST /finish -> 200
    let (access_url, access_handle) = serve_scripted(vec![
        ScriptedResponse::Reply {
            status: 409,
            content_type: "application/json",
            body: r#"{"error":"conflict"}"#.to_string(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: access_http_reservation(),
        },
        ScriptedResponse::Reply {
            status: 204,
            content_type: "application/octet-stream",
            body: String::new(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: r#"{"ok":true}"#.to_string(),
        },
        ScriptedResponse::Reply {
            status: 409,
            content_type: "application/json",
            body: r#"{"error":"conflict"}"#.to_string(),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: s3_parts_reservation(payload.len(), &provider_url),
        },
        ScriptedResponse::Reply {
            status: 200,
            content_type: "application/json",
            body: r#"{"ok":true}"#.to_string(),
        },
    ])
    .await;

    let client = AccessClient::new(access_url);
    let identity = HostIdentity::generate();
    let expires = crate::util::now_unix_ms() + 60_000;

    client
        .upload_attachment_object(
            payload,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            expires,
            &identity,
        )
        .await
        .expect("initial access-http upload should succeed");
    assert_eq!(
        client
            .reserve_mode
            .load(std::sync::atomic::Ordering::Relaxed),
        RESERVE_MODE_HTTP
    );

    client
        .upload_attachment_object(
            payload,
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-2",
            expires,
            &identity,
        )
        .await
        .expect("upload after Access switches to S3 should recover without restart");
    assert_eq!(
        client
            .reserve_mode
            .load(std::sync::atomic::Ordering::Relaxed),
        RESERVE_MODE_S3
    );

    provider_task.await.unwrap();
    let requests = access_handle.await.unwrap();
    assert_eq!(requests.len(), 7);
    assert!(requests[4].contains("POST /v1/relay/objects "));
    assert!(
        requests[4].contains("\"partIntents\":[]"),
        "cached HTTP upload should omit S3 part intents on first attempt"
    );
    assert!(
        requests[5].contains("\"partNumber\":1"),
        "fallback retry after HTTP->S3 switch must include S3 part intents"
    );
}
