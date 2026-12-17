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

#[tokio::test]
async fn relay_objects_are_fetched_with_a_host_signature() {
    let (url, captured) = serve_once(200, "ciphertext-bytes").await;
    let identity = HostIdentity::generate();
    let bytes = AccessClient::new(url)
        .fetch_relay_object("0123456789abcdef0123456789abcdef", &identity)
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
async fn a_rejected_relay_fetch_is_typed() {
    let (url, captured) = serve_once(403, "{}").await;
    let error = AccessClient::new(url)
        .fetch_relay_object(
            "0123456789abcdef0123456789abcdef",
            &HostIdentity::generate(),
        )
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
