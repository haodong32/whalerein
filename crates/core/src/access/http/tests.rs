use super::*;
use crate::api::test_support::{MockResponse, MockServer};
use std::sync::Arc;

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

fn host_page(host_id: &str) -> whalerein_proto::HostList {
    whalerein_proto::HostList {
        hosts: vec![whalerein_proto::HostInfo {
            host_id: host_id.into(),
            online: true,
            protocol_version: 1,
            fingerprint: "f".into(),
            ..Default::default()
        }],
    }
}

#[tokio::test]
async fn host_directory_follows_access_truncation_pages() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let server = MockServer::start_with_headers(
        Arc::new(move |request| {
            observed.lock().unwrap().push(request.path.clone());
            let host_id = if request.path.contains("offset=1") {
                "host-2"
            } else {
                "host-1"
            };
            MockResponse::json(200, &host_page(host_id))
        }),
        Arc::new(|request| {
            let truncated = !request.path.contains("offset=1");
            vec![(
                "X-Whalerein-Hosts-Truncated".to_owned(),
                if truncated { "true" } else { "false" }.to_owned(),
            )]
        }),
    )
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let (hosts, complete) = client.inspect_hosts().await.unwrap();
    assert!(complete, "the second page reported the directory complete");
    assert_eq!(
        hosts
            .iter()
            .map(|host| host.host_id.as_str())
            .collect::<Vec<_>>(),
        ["host-1", "host-2"]
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0], "/v1/hosts");
    assert_eq!(seen[1], "/v1/hosts?offset=1");
}

#[tokio::test]
async fn host_directory_refuses_a_truncated_page_that_adds_no_hosts() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let server = MockServer::start_with_headers(
        Arc::new(move |_request| {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            MockResponse::json(200, &host_page("host-1"))
        }),
        Arc::new(|_| vec![("X-Whalerein-Hosts-Truncated".to_owned(), "true".to_owned())]),
    )
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let (hosts, complete) = client.inspect_hosts().await.unwrap();
    assert!(
        !complete,
        "a page repeating only Hosts already seen proves nothing complete"
    );
    assert_eq!(hosts.len(), 1);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the duplicate page is fetched once and then reported incomplete"
    );

    let error = client
        .list_hosts()
        .await
        .expect_err("callers must not receive a silently truncated Host directory");
    assert_eq!(error.kind, AccessErrorKind::Transport);
}

#[tokio::test]
async fn host_directory_absent_truncation_header_remains_complete() {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let server = MockServer::start(Arc::new(move |_request| {
        observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        MockResponse::json(200, &host_page("host-1"))
    }))
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let (hosts, complete) = client.inspect_hosts().await.unwrap();
    assert!(
        complete,
        "a pre-pagination Access listed the whole directory without the header"
    );
    assert_eq!(hosts.len(), 1);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the legacy complete listing needs one request"
    );
}

#[tokio::test]
async fn host_directory_malformed_truncation_header_is_paginated() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let server = MockServer::start_with_headers(
        Arc::new(move |request| {
            observed.lock().unwrap().push(request.path.clone());
            let host_id = if request.path.contains("offset=1") {
                "host-2"
            } else {
                "host-1"
            };
            MockResponse::json(200, &host_page(host_id))
        }),
        Arc::new(|request| {
            let value = if request.path.contains("offset=1") {
                "false"
            } else {
                "unexpected"
            };
            vec![("X-Whalerein-Hosts-Truncated".to_owned(), value.to_owned())]
        }),
    )
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let (hosts, complete) = client.inspect_hosts().await.unwrap();
    assert!(complete, "the second page explicitly completed the listing");
    assert_eq!(
        hosts
            .iter()
            .map(|host| host.host_id.as_str())
            .collect::<Vec<_>>(),
        ["host-1", "host-2"]
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "a malformed truncation value must not be trusted as complete"
    );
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
    for (status, expected) in [
        (StatusCode::BAD_REQUEST, Some(ErrorCode::InvalidArgument)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(ErrorCode::InvalidArgument),
        ),
        (StatusCode::UNAUTHORIZED, Some(ErrorCode::Unauthorized)),
        (StatusCode::FORBIDDEN, Some(ErrorCode::Forbidden)),
        (StatusCode::NOT_FOUND, Some(ErrorCode::NotFound)),
        (StatusCode::CONFLICT, Some(ErrorCode::Conflict)),
        (StatusCode::GONE, Some(ErrorCode::Expired)),
        (StatusCode::TOO_MANY_REQUESTS, Some(ErrorCode::RateLimited)),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Some(ErrorCode::Unavailable),
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some(ErrorCode::Unavailable),
        ),
        (StatusCode::IM_A_TEAPOT, None),
    ] {
        assert_eq!(status_to_error_code(status), expected, "{status}");
    }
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

fn quota_error(reset_at: Option<&str>) -> AccessError {
    let mut body = serde_json::json!({
        "code": "quota_exhausted",
        "reason": "quota_exhausted",
        "meter": "relay",
    });
    if let Some(reset_at) = reset_at {
        body["resetAt"] = serde_json::Value::String(reset_at.into());
    }
    parse_error_body(StatusCode::TOO_MANY_REQUESTS, body.to_string().as_bytes())
}

#[test]
fn a_quota_refusal_keeps_its_meter_and_reset_instant() {
    let error = quota_error(Some("2030-01-02T03:04:05Z"));
    assert_eq!(error.kind, AccessErrorKind::Http);
    assert_eq!(error.status, Some(429));
    assert!(error.quota_exhausted());
    // The shared `quota_exhausted` code, not the generic 429 rate limit.
    assert_eq!(error.code, Some(ErrorCode::QuotaExhausted));
    assert_eq!(error.meter.as_deref(), Some("relay"));
    assert_eq!(error.reset_at.as_deref(), Some("2030-01-02T03:04:05Z"));
    assert!(error.terminal_authority_reason().is_none());
    assert!(!error.is_retryable_transport());

    let mapped = CoreError::from(error);
    assert!(matches!(
        &mapped,
        CoreError::QuotaExhausted {
            meter: Some(meter),
            reset_at: Some(reset_at),
            ..
        } if meter == "relay" && reset_at == "2030-01-02T03:04:05Z"
    ));
    assert_eq!(mapped.code(), "quota_exhausted");
    assert_eq!(mapped.action(), "retry");
    assert_eq!(mapped.exit_code(), 8);
    assert_eq!(mapped.source_layer(), "access");
    assert!(!mapped.device_authorization_lost());
}

#[test]
fn a_quota_refusal_without_a_reset_is_still_a_quota_state() {
    let error = quota_error(None);
    assert!(error.quota_exhausted());
    assert_eq!(error.reset_at, None);
    let mapped = CoreError::from(error);
    assert!(matches!(
        mapped,
        CoreError::QuotaExhausted {
            meter: Some(_),
            reset_at: None,
            retry_after_ms: None,
        }
    ));
}

#[test]
fn an_unparsable_reset_is_preserved_instead_of_becoming_a_generic_retry() {
    let error = quota_error(Some("not-a-timestamp"));
    assert_eq!(error.reset_at.as_deref(), Some("not-a-timestamp"));
    let mapped = CoreError::from(error);
    assert!(matches!(
        mapped,
        CoreError::QuotaExhausted {
            reset_at: Some(reset_at),
            ..
        } if reset_at == "not-a-timestamp"
    ));
}

#[test]
fn a_wrong_typed_reset_field_still_reports_the_quota_state() {
    let error = parse_error_body(
        StatusCode::TOO_MANY_REQUESTS,
        br#"{"code":"quota_exhausted","reason":"quota_exhausted","meter":"relay","resetAt":42}"#,
    );
    assert!(error.quota_exhausted());
    assert_eq!(error.reset_at, None);
    let mapped = CoreError::from(error);
    assert!(matches!(
        mapped,
        CoreError::QuotaExhausted { reset_at: None, .. }
    ));
    assert!(!mapped.device_authorization_lost());
}

#[test]
fn existing_authority_reasons_keep_their_generic_terminal_mapping() {
    for reason in [
        "session_revoked",
        "grant_revoked",
        "host_removed",
        "host_disabled",
        "authority_unavailable",
    ] {
        let error = parse_error_body(
            StatusCode::FORBIDDEN,
            format!(r#"{{"code":"forbidden","reason":"{reason}"}}"#).as_bytes(),
        );
        assert_eq!(error.code, Some(ErrorCode::Forbidden));
        assert!(error.terminal_authority_reason() == Some(reason));
        let mapped = CoreError::from(error);
        assert!(
            matches!(&mapped, CoreError::AuthorityClosed(actual) if actual == reason),
            "{reason} mapped to {mapped:?}"
        );
        assert_eq!(mapped.code(), "authority_closed");
        assert_eq!(mapped.action(), "reauth");
        assert_eq!(mapped.exit_code(), 4);
    }
}

#[test]
fn error_codes_accept_numeric_values_and_ignore_unusable_ones() {
    let numeric = parse_error_body(
        StatusCode::GONE,
        format!(
            r#"{{"code":{},"message":"expired"}}"#,
            ErrorCode::Expired as i32
        )
        .as_bytes(),
    );
    assert_eq!(numeric.code, Some(ErrorCode::Expired));

    // An unknown numeric value, a float and a non-scalar keep the status
    // fallback instead of failing the whole body.
    for code in [r#"9999"#, r#"1.5"#, r#"true"#, r#"[]"#] {
        let error = parse_error_body(
            StatusCode::CONFLICT,
            format!(r#"{{"code":{code},"message":"conflict"}}"#).as_bytes(),
        );
        assert_eq!(error.code, Some(ErrorCode::Conflict), "{code}");
        assert_eq!(error.message, "conflict");
    }
}

#[test]
fn a_malformed_error_body_keeps_the_status_fallback() {
    for bytes in [&b"not json"[..], &b""[..], &b"[]"[..]] {
        let error = parse_error_body(StatusCode::BAD_GATEWAY, bytes);
        assert_eq!(error.kind, AccessErrorKind::Http);
        assert_eq!(error.status, Some(502));
        assert_eq!(error.code, Some(ErrorCode::Unavailable));
        assert_eq!(error.message, "Access returned HTTP 502");
        assert_eq!(error.reason, "");
        assert_eq!(error.meter, None);
        assert_eq!(error.reset_at, None);
    }
}

#[test]
fn quota_metadata_with_unusable_values_is_dropped_without_losing_the_state() {
    let body = serde_json::json!({
        "code": "quota_exhausted",
        "reason": "quota_exhausted",
        "meter": "",
        "resetAt": "bad\nvalue",
    });
    let error = parse_error_body(StatusCode::TOO_MANY_REQUESTS, body.to_string().as_bytes());
    assert!(error.quota_exhausted());
    assert_eq!(error.meter, None);
    assert_eq!(error.reset_at, None);
    assert!(matches!(
        CoreError::from(error),
        CoreError::QuotaExhausted { .. }
    ));

    let long = "x".repeat(201);
    let error = parse_error_body(
        StatusCode::TOO_MANY_REQUESTS,
        format!(r#"{{"code":"quota_exhausted","reason":"quota_exhausted","meter":"{long}"}}"#)
            .as_bytes(),
    );
    assert_eq!(error.meter, None);
    assert!(error.quota_exhausted());
}

#[test]
fn recognized_error_codes_still_parse_from_proto_json() {
    let error = parse_error_body(
        StatusCode::GONE,
        br#"{"code":"expired","message":"expired","traceId":"t"}"#,
    );
    assert_eq!(error.code, Some(ErrorCode::Expired));
    assert_eq!(error.message, "expired");
    assert_eq!(error.reason, "");
    assert_eq!(error.meter, None);
    assert_eq!(error.reset_at, None);
}

#[tokio::test]
async fn authority_check_accepts_a_live_grant_and_surfaces_a_quota_block() {
    let live = MockServer::start(Arc::new(|_| MockResponse {
        status: 204,
        body: Vec::new(),
        delay_ms: 0,
    }))
    .await;
    let client = AccessClient::new(live.url(), Some("device-token".into())).unwrap();
    client.host_authority("host-1").await.unwrap();

    let blocked = MockServer::start(Arc::new(|_| MockResponse {
        status: 429,
        body: br#"{"code":"quota_exhausted","reason":"quota_exhausted","meter":"relay","resetAt":"2030-01-02T03:04:05Z"}"#.to_vec(),
        delay_ms: 0,
    }))
    .await;
    let client = AccessClient::new(blocked.url(), Some("device-token".into())).unwrap();
    let error = client.host_authority("host-1").await.unwrap_err();
    assert!(error.quota_exhausted());
    let mapped = CoreError::from(error);
    assert!(matches!(
        &mapped,
        CoreError::QuotaExhausted {
            meter: Some(meter),
            reset_at: Some(reset_at),
            ..
        } if meter == "relay" && reset_at == "2030-01-02T03:04:05Z"
    ));
    assert!(!mapped.device_authorization_lost());
}

#[tokio::test]
async fn an_empty_directory_request_is_refused_before_any_network_call() {
    let client = AccessClient::new(Url::parse("https://example.test").unwrap(), None).unwrap();
    let error = client
        .host_directory("https://example.test", "", "invitation-token")
        .await
        .unwrap_err();
    assert_eq!(error.kind, AccessErrorKind::Protocol);
    assert_eq!(error.message, "invalid directory request");
}

#[tokio::test]
async fn a_finished_managed_session_is_a_terminal_session_revocation() {
    let server = MockServer::start(Arc::new(|_| {
        MockResponse::json(200, &whalerein_proto::HostList::default())
    }))
    .await;
    let client = AccessClient::new(server.url(), Some("device-token".into()))
        .unwrap()
        .with_cloud_session(
            "session-1".into(),
            Arc::new(crate::security::MemorySecretStore::new()),
        );
    let error = client.list_hosts().await.unwrap_err();
    assert_eq!(error.status, Some(401));
    assert_eq!(error.reason, "session_revoked");
    assert_eq!(error.meter, None);
    assert_eq!(error.reset_at, None);
    assert!(error.terminal_authority_reason() == Some("session_revoked"));
    let mapped = CoreError::from(error);
    assert!(matches!(&mapped, CoreError::AuthorityClosed(reason) if reason == "session_revoked"));
}

#[tokio::test]
async fn a_standalone_client_has_no_session_proof_key() {
    // The in-band `SessionProof` is only signed by a managed Cloud session; a
    // standalone device token must send an empty message-3 payload instead.
    let client = AccessClient::new(
        Url::parse("https://example.test").unwrap(),
        Some("t".into()),
    )
    .unwrap();
    assert!(client.session_proof_key().unwrap().is_none());

    // A managed client without a locally retained proof key cannot sign either.
    let managed = AccessClient::new(
        Url::parse("https://example.test").unwrap(),
        Some("t".into()),
    )
    .unwrap()
    .with_cloud_session(
        "session-1".into(),
        Arc::new(crate::security::MemorySecretStore::new()),
    );
    assert!(managed.session_proof_key().unwrap().is_none());
}

/// Read one HTTP request (headers + declared body) from a socket.
async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await.unwrap();
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= end + 4 + length {
                return String::from_utf8_lossy(&buffer).into_owned();
            }
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

async fn relay_with_status(status: u16, body: &'static str) -> (Result<(), AccessError>, String) {
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        let response = format!(
            "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        request
    });
    let client = AccessClient::new(
        Url::parse(&format!("http://{address}")).unwrap(),
        Some("permit".into()),
    )
    .unwrap();
    let result = client.relay_authority("host-1", b"authority-bytes").await;
    (result, server.await.unwrap())
}

#[tokio::test]
async fn authority_relay_posts_the_scoped_payload_to_the_host() {
    let (result, request) = relay_with_status(200, "{\"state\":\"forwarded\"}").await;
    result.unwrap();
    let head = request.to_ascii_lowercase();
    assert!(
        head.starts_with("post /v1/hosts/host-1/authority "),
        "{head}"
    );
    assert!(head.contains("authorization: bearer permit"), "{head}");
    assert!(
        request.contains("\"authority\":\"YXV0aG9yaXR5LWJ5dGVz\""),
        "{request}"
    );
}

#[tokio::test]
async fn authority_relay_surfaces_access_rejection() {
    let (result, _) = relay_with_status(409, "{\"code\":\"authority_scope_mismatch\"}").await;
    assert!(result.is_err());
}

#[tokio::test]
async fn self_status_step_sends_the_current_relay_epoch_and_protocol() {
    let captured = Arc::new(std::sync::Mutex::new(None));
    let seen = captured.clone();
    let server = MockServer::start(Arc::new(move |request| {
        *seen.lock().unwrap() = Some(request);
        MockResponse::empty(400)
    }))
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let step = whalerein_proto::SelfStatusRequest {
        grant_id: "grant-1".into(),
        challenge: vec![7; 32],
        device_id: "device-1".into(),
        handshake_frame: vec![1],
        finish: false,
    };
    let error = client.self_status_step("host-1", &step).await.unwrap_err();
    assert_eq!(error.status, Some(400));
    let request = captured.lock().unwrap().take().unwrap();
    assert_eq!(request.method, "POST");
    assert!(request.path.ends_with("/v1/hosts/host-1/self-status"));
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(
        body.get("relayVersion")
            .or_else(|| body.get("relay_version")),
        Some(&serde_json::json!(crate::access::transport::RELAY_EPOCH_V6))
    );
    assert_eq!(
        body.get("protocolVersion")
            .or_else(|| body.get("protocol_version")),
        Some(&serde_json::json!(whalerein_proto::PROTOCOL_VERSION))
    );
}

#[test]
fn transport_error_chains_classify_tls_trust_and_local_network_denial() {
    // A rustls certificate rejection wrapped the way the HTTP/WebSocket stacks
    // wrap it: several layers of io/connect errors around the typed error.
    let certificate = rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer);
    let inner = std::io::Error::other(certificate);
    let wrapped = std::io::Error::new(std::io::ErrorKind::InvalidData, inner);
    assert!(is_certificate_rejection(&wrapped));
    assert!(!is_network_denial(&wrapped));
    // The message fallback also catches a wrapper that erased the typed error.
    let message_only = std::io::Error::other("invalid peer certificate: unknown issuer");
    assert!(is_certificate_rejection(&message_only));

    for denied in [
        std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        std::io::Error::from(std::io::ErrorKind::NetworkUnreachable),
        std::io::Error::from(std::io::ErrorKind::HostUnreachable),
        std::io::Error::other("connect failed: operation not permitted"),
    ] {
        assert!(
            is_network_denial(&denied),
            "did not classify network denial {denied:?}"
        );
        assert!(!is_certificate_rejection(&denied));
    }
    // An ordinary refused connection is neither.
    let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
    assert!(!is_network_denial(&refused));
    assert!(!is_certificate_rejection(&refused));
}

#[tokio::test]
async fn an_untrusted_tls_certificate_is_tls_untrusted_not_a_generic_outage() {
    // The TLS server presents a self-signed certificate that the platform trust
    // store rejects, so the HTTPS client must report a trust failure instead of
    // collapsing it into `not_sent`/`transport`.
    let (server, _ca_pem) = MockServer::start_tls(Arc::new(|_request| {
        MockResponse::json(200, &Vec::<String>::new())
    }))
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let error = client.list_hosts().await.unwrap_err();
    assert_eq!(
        error.kind,
        AccessErrorKind::TlsUntrusted,
        "unexpected TLS failure classification: {error:?}"
    );
    assert!(error.status.is_none());
    server.stop();
}
