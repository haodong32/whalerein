use super::*;

#[tokio::test]
async fn regional_host_list_never_treats_explicit_truncation_as_complete() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (header, expected) in [("true", false), ("false", true), ("invalid", false)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 1024];
            assert_ne!(stream.read(&mut request).await.unwrap(), 0);
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\nX-Whalerein-Hosts-Truncated: {header}\r\n\r\n{{}}"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let address = Url::parse(&format!("http://{address}")).unwrap();
        let client = AccessClient::new(address, None).unwrap();
        let (_, complete) = client.inspect_hosts().await.unwrap();
        assert_eq!(complete, expected);
        server.await.unwrap();
    }
}

#[test]
fn rejects_invalid_base_urls() {
    for value in [
        "not-a-url",
        "ftp://example.test",
        "https://user:pw@example.test",
    ] {
        let parsed = Url::parse(value);
        assert!(
            parsed.is_err() || AccessClient::new(parsed.unwrap(), None).is_err(),
            "expected reject: {value}"
        );
    }
}

#[test]
fn preserves_base_path_when_building_endpoints() {
    let client = AccessClient::new(
        Url::parse("https://example.test/prefix").unwrap(),
        Some("token".into()),
    )
    .unwrap();
    assert_eq!(
        client.endpoint(&["v1", "hosts"]).unwrap().as_str(),
        "https://example.test/prefix/v1/hosts"
    );
    assert_eq!(
        client
            .endpoint(&["v1", "hosts", "h-1", "requests"])
            .unwrap()
            .as_str(),
        "https://example.test/prefix/v1/hosts/h-1/requests"
    );
    assert_eq!(
        client
            .endpoint(&["v1", "requests", "r 1"])
            .unwrap()
            .as_str(),
        "https://example.test/prefix/v1/requests/r%201"
    );
}

#[test]
fn maps_http_statuses_to_stable_codes() {
    assert_eq!(
        status_to_error_code(StatusCode::UNAUTHORIZED),
        Some(ErrorCode::Unauthorized)
    );
    assert_eq!(
        status_to_error_code(StatusCode::CONFLICT),
        Some(ErrorCode::Conflict)
    );
    assert_eq!(
        status_to_error_code(StatusCode::SERVICE_UNAVAILABLE),
        Some(ErrorCode::Unavailable)
    );
    assert_eq!(status_to_error_code(StatusCode::IM_A_TEAPOT), None);
}

#[test]
fn classifies_terminal_and_nonterminal_statuses() {
    assert!(is_terminal(OnlineStatus::Succeeded as i32));
    assert!(is_terminal(OnlineStatus::HostOffline as i32));
    assert!(!is_terminal(OnlineStatus::Received as i32));
    assert!(!is_terminal(OnlineStatus::HostAccepted as i32));
    assert!(!is_terminal(OnlineStatus::Unspecified as i32));
    assert!(is_terminal(OnlineStatus::Rejected as i32));
    assert!(is_terminal(OnlineStatus::Failed as i32));
    // Unknown stops polling this request but can later be recovered by command ID.
    assert!(is_terminal(OnlineStatus::Unknown as i32));
    assert!(!is_terminal(999));
}

#[test]
fn sanitizes_error_messages() {
    assert_eq!(sanitize_message("a\nb".into()), "a b");
    assert_eq!(sanitize_message(String::new()), "request failed");
    assert!(sanitize_message("x".repeat(1000)).len() <= 200);
}

#[test]
fn error_message_byte_limit_preserves_utf8_without_panicking() {
    let sanitized = sanitize_message(format!("x{}", "🦀".repeat(60)));
    assert!(sanitized.len() <= 200);
    assert!(sanitized.starts_with('x'));
    assert!(!sanitized.contains('\u{fffd}'));
}

#[test]
fn debug_never_contains_token() {
    let client = AccessClient::new(
        Url::parse("https://example.test").unwrap(),
        Some("secret-token".into()),
    )
    .unwrap();
    let debug = format!("{client:?}");
    assert!(!debug.contains("secret-token"));
    assert!(debug.contains("authenticated: true"));
}
