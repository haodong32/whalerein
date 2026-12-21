#[path = "../../../tests/fixtures/http.rs"]
mod http;
use http::read_http_request;

use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;

#[tokio::test]
async fn attachment_upload_uses_http_object() {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for index in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_http_request(&mut stream)
                .await
                .expect("complete request");
            let response = match index {
                0 => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef"}"#;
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
    });
    let reference = AccessClient::new(format!("http://{address}"))
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            whalerein_hub::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap();
    assert_eq!(reference.ciphertext_bytes, 6);
}

fn spooled_file(contents: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("spool.bin");
    std::fs::write(&path, contents).unwrap();
    (dir, path)
}

async fn upload_spooled_file(
    path: &std::path::Path,
    bytes_len: u64,
    url: String,
) -> Result<whalerein_proto::PayloadReference, whalerein_hub::transport::access::AccessError> {
    let file = std::fs::File::open(path).unwrap();
    AccessClient::new(url)
        .upload_attachment_file(
            &file,
            bytes_len,
            &[3u8; 32],
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            whalerein_hub::util::now_unix_ms() + 60_000,
            "trace-test",
            &HostIdentity::generate(),
        )
        .await
}

#[tokio::test]
async fn attachment_file_upload_streams_presigned_s3_parts() {
    use tokio::io::AsyncWriteExt;
    let (_dir, path) = spooled_file(b"hello");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let part_url = format!("http://{address}/part/1");
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream)
                .await
                .expect("complete request");
            requests.push(String::from_utf8_lossy(&request).into_owned());
            let response = match index {
                0 => {
                    let body = format!(
                        r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadParts":[{{"partNumber":1,"partBytes":5,"md5":"x","url":"{part_url}","headers":[{{"name":"x-part-token","value":"token"}}]}}]}}"#
                    );
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                1 => "HTTP/1.1 200 OK\r\netag: \"etag-1\"\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                _ => "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    let reference = upload_spooled_file(&path, 5, format!("http://{address}"))
        .await
        .unwrap();
    assert_eq!(reference.object_id, "0123456789abcdef0123456789abcdef");
    assert_eq!(reference.owner_node_id, "access");
    assert_eq!(reference.ciphertext_bytes, 5);
    assert_eq!(
        reference.purpose,
        whalerein_proto::PayloadPurpose::AttachmentPart as i32
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].starts_with("POST /v1/relay/objects "));
    assert!(requests[1].starts_with("PUT /part/1 "));
    assert!(requests[1]
        .to_ascii_lowercase()
        .contains("x-part-token: token"));
    assert!(requests[1].contains("hello"));
    assert!(
        requests[2].starts_with("POST /v1/relay/objects/0123456789abcdef0123456789abcdef/finish ")
    );
    assert!(requests[2].contains("etag-1"));
}

#[tokio::test]
async fn attachment_file_upload_retries_without_parts_on_manifest_refusal() {
    use tokio::io::AsyncWriteExt;
    let (_dir, path) = spooled_file(b"hello");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut bodies = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let raw = read_http_request(&mut stream)
                .await
                .expect("complete request");
            let request = String::from_utf8_lossy(&raw);
            bodies.push(request[request.find("\r\n\r\n").unwrap() + 4..].to_string());
            let response = if index == 0 {
                "HTTP/1.1 409 Conflict\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        bodies
    });
    let error = upload_spooled_file(&path, 5, format!("http://{address}"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub::transport::access::AccessError::Rejected { status: 500 }
    ));
    let bodies = server.await.unwrap();
    assert_eq!(bodies.len(), 2);
    let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    assert_eq!(first["partIntents"].as_array().unwrap().len(), 1);
    assert!(second["partIntents"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn attachment_file_upload_does_not_retry_a_500_refusal() {
    use tokio::io::AsyncWriteExt;
    let (_dir, path) = spooled_file(b"hello");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut bodies = Vec::new();
        // A server error is an authoritative refusal for this deployment; an
        // empty-manifest retry would be invalid on S3 and hide the real status.
        let (mut stream, _) = listener.accept().await.unwrap();
        let raw = read_http_request(&mut stream)
            .await
            .expect("complete request");
        let request = String::from_utf8_lossy(&raw);
        bodies.push(request[request.find("\r\n\r\n").unwrap() + 4..].to_string());
        stream
            .write_all(
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        bodies
    });
    let error = upload_spooled_file(&path, 5, format!("http://{address}"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub::transport::access::AccessError::Rejected { status: 500 }
    ));
    let bodies = server.await.unwrap();
    assert_eq!(bodies.len(), 1);
    let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(first["partIntents"].as_array().unwrap().len(), 1);
}

#[test]
fn stored_attachment_metadata_rejects_undecodable_bytes() {
    use whalerein_hub::transport::attachment_object::{open_metadata, ObjectCacheError};
    let identity = whalerein_hub::transport::crypto::HostIdentity::generate();
    assert!(matches!(
        open_metadata(
            &identity,
            "cache",
            "0123456789abcdef0123456789abcdef",
            b"not-a-protobuf",
            [0u8; 32],
        ),
        Err(ObjectCacheError::Malformed)
    ));
    assert!(matches!(
        open_metadata(
            &identity,
            "cache",
            "0123456789abcdef0123456789abcdef",
            &[],
            [0u8; 32],
        ),
        Err(ObjectCacheError::Malformed)
    ));
}

async fn serve_scripted<F>(build: F) -> (String, tokio::task::JoinHandle<Vec<String>>)
where
    F: FnOnce(std::net::SocketAddr) -> Vec<String> + Send + 'static,
{
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = build(address);
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_http_request(&mut stream)
                .await
                .expect("complete request");
            requests.push(String::from_utf8_lossy(&request).into_owned());
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    (format!("http://{address}"), server)
}

fn json_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn then_response(status: &str, headers: &str) -> String {
    format!("HTTP/1.1 {status}\r\n{headers}content-length: 0\r\nconnection: close\r\n\r\n")
}

fn request_body(request: &str) -> &str {
    request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default()
}

fn multipart_reservation(address: std::net::SocketAddr, bytes: u64) -> String {
    let body = format!(
        r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadParts":[{{"partNumber":1,"partBytes":{bytes},"md5":"x","url":"http://{address}/part/1"}}]}}"#
    );
    json_response(&body)
}

#[tokio::test]
async fn attachment_file_upload_reports_a_rejected_part() {
    let (_dir, path) = spooled_file(b"hello");
    let (url, server) = serve_scripted(|address| {
        vec![
            multipart_reservation(address, 5),
            then_response("403 Forbidden", ""),
        ]
    })
    .await;
    let error = upload_spooled_file(&path, 5, url).await.unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub::transport::access::AccessError::Rejected { status: 403 }
    ));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn attachment_file_upload_reports_a_rejected_finish() {
    let (_dir, path) = spooled_file(b"hello");
    let (url, server) = serve_scripted(|address| {
        vec![
            multipart_reservation(address, 5),
            then_response("200 OK", "etag: \"e\"\r\n"),
            then_response("502 Bad Gateway", ""),
        ]
    })
    .await;
    let error = upload_spooled_file(&path, 5, url).await.unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub::transport::access::AccessError::Rejected { status: 502 }
    ));
    assert_eq!(server.await.unwrap().len(), 3);
}

#[tokio::test]
async fn attachment_file_upload_accepts_an_absolute_object_url() {
    let (_dir, path) = spooled_file(b"hello");
    let (url, server) = serve_scripted(|address| {
        let body = format!(
            r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"http://{address}/objects/1"}}"#
        );
        vec![
            json_response(&body),
            then_response("204 No Content", ""),
            then_response("200 OK", ""),
        ]
    })
    .await;
    let reference = upload_spooled_file(&path, 5, url).await.unwrap();
    assert_eq!(reference.ciphertext_bytes, 5);
    let requests = server.await.unwrap();
    assert!(requests[1].starts_with("PUT /objects/1 "));
    assert_eq!(requests.len(), 3);
}

#[tokio::test]
async fn in_memory_attachment_upload_reports_a_rejected_part() {
    let (url, server) = serve_scripted(|address| {
        vec![
            multipart_reservation(address, 6),
            then_response("403 Forbidden", ""),
        ]
    })
    .await;
    let error = AccessClient::new(url)
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            whalerein_hub::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub::transport::access::AccessError::Rejected { status: 403 }
    ));
    assert_eq!(server.await.unwrap().len(), 2);
}

#[tokio::test]
async fn in_memory_attachment_upload_reports_a_rejected_finish() {
    let (url, server) = serve_scripted(|address| {
        vec![
            multipart_reservation(address, 6),
            then_response("200 OK", "etag: \"e\"\r\n"),
            then_response("503 Service Unavailable", ""),
        ]
    })
    .await;
    let error = AccessClient::new(url)
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            whalerein_hub::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub::transport::access::AccessError::Rejected { status: 503 }
    ));
    assert_eq!(server.await.unwrap().len(), 3);
}

#[tokio::test]
async fn in_memory_attachment_upload_accepts_an_absolute_object_url() {
    let (url, server) = serve_scripted(|address| {
        let body = format!(
            r#"{{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"http://{address}/objects/1"}}"#
        );
        vec![
            json_response(&body),
            then_response("200 OK", ""),
            then_response("200 OK", ""),
        ]
    })
    .await;
    let reference = AccessClient::new(url)
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            whalerein_hub::util::now_unix_ms() + 60_000,
            &HostIdentity::generate(),
        )
        .await
        .unwrap();
    assert_eq!(reference.ciphertext_bytes, 6);
    assert_eq!(server.await.unwrap().len(), 3);
}

#[tokio::test]
async fn attachment_uploads_keep_the_requested_expiry() {
    let expiry = whalerein_hub::util::now_unix_ms() + 15 * 60 * 1000;
    let identity = HostIdentity::generate();

    let (_dir, path) = spooled_file(b"hello");
    let (url, server) = serve_scripted(|address| {
        vec![
            multipart_reservation(address, 5),
            then_response("200 OK", "etag: \"e\"\r\n"),
            then_response("200 OK", ""),
        ]
    })
    .await;
    let file = std::fs::File::open(&path).unwrap();
    let reference = AccessClient::new(url)
        .upload_attachment_file(
            &file,
            5,
            &[3u8; 32],
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            expiry,
            "trace-test",
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(
        reference.expires_at_unix_ms, expiry,
        "the file upload must not shorten the object lifetime"
    );
    let requests = server.await.unwrap();
    let reserve: serde_json::Value = serde_json::from_str(request_body(&requests[0])).unwrap();
    assert_eq!(reserve["expiresAtUnixMs"].as_i64(), Some(expiry));

    let (url, server) = serve_scripted(|address| {
        vec![
            multipart_reservation(address, 6),
            then_response("200 OK", "etag: \"e\"\r\n"),
            then_response("200 OK", ""),
        ]
    })
    .await;
    let reference = AccessClient::new(url)
        .upload_attachment_object(
            b"sealed",
            "host-1",
            "device-1",
            "session-1",
            "channel-1",
            "part-1",
            expiry,
            &identity,
        )
        .await
        .unwrap();
    assert_eq!(
        reference.expires_at_unix_ms, expiry,
        "the in-memory upload must not shorten the object lifetime"
    );
    let requests = server.await.unwrap();
    let reserve: serde_json::Value = serde_json::from_str(request_body(&requests[0])).unwrap();
    assert_eq!(reserve["expiresAtUnixMs"].as_i64(), Some(expiry));
}
