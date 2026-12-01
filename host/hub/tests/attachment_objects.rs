use whalerein_hub::transport::access::AccessClient;
use whalerein_hub::transport::crypto::HostIdentity;

#[tokio::test]
async fn attachment_upload_uses_http_object() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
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
