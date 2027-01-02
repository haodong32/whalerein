//! Wire-contract tests for the shared read-only Cloud account client.
//!
//! The client is driven against a loopback listener that answers exactly one
//! request, so every case pins a real HTTP contract (method, path, bearer
//! credential, status and body handling) without touching the network.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;
use whalerein_cloud_account::{
    has_explicit_authority, parse_api_origin, valid_session_id, validate_session, AccountApi,
    AccountError, AccountSessionState, CloudEnvironment, MAX_BODY,
};

/// Install the crypto provider the workspace's no-provider rustls backend
/// expects before any client is built. Later installs are harmless.
fn install_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

fn api(origin: Url) -> AccountApi {
    install_crypto_provider();
    AccountApi::new(reqwest::Client::new(), origin).expect("loopback test origin is valid")
}

fn header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

async fn read_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        let read = stream.read(&mut chunk).await.unwrap();
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(head_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..head_end + 4]).to_ascii_lowercase();
            let content_length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buffer.len() >= head_end + 4 + content_length {
                break;
            }
        }
    }
    String::from_utf8(buffer).unwrap()
}

/// Serve one request with a fixed response and report the request head back to
/// the test. The listener uses port 0, so cases never collide.
async fn respond_once(
    status_line: &str,
    headers: &str,
    body: Vec<u8>,
) -> (Url, std::sync::mpsc::Receiver<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let status_line = status_line.to_owned();
    let headers = headers.to_owned();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_request(&mut stream).await;
        let _ = sender.send(request);
        let head = format!(
            "HTTP/1.1 {status_line}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(&body).await;
    });
    (Url::parse(&format!("http://{address}")).unwrap(), receiver)
}

fn error_kind(error: &AccountError) -> &'static str {
    match error {
        AccountError::Unauthorized => "unauthorized",
        AccountError::SessionExpired => "session_expired",
        AccountError::NotFound => "not_found",
        AccountError::DeviceNotRegistered => "device_not_registered",
        AccountError::Protocol => "protocol",
        AccountError::Timeout => "timeout",
        AccountError::Unavailable => "unavailable",
        AccountError::InvalidInput(_) => "invalid_input",
    }
}

#[test]
fn environment_parse_and_as_str_share_the_lowercase_tokens() {
    for (environment, token) in [
        (CloudEnvironment::Local, "local"),
        (CloudEnvironment::Staging, "staging"),
        (CloudEnvironment::Production, "production"),
    ] {
        assert_eq!(environment.as_str(), token);
        assert_eq!(CloudEnvironment::parse(token), Ok(environment));
        assert_eq!(
            serde_json::from_str::<CloudEnvironment>(&format!("\"{token}\"")).unwrap(),
            environment
        );
    }
    assert_eq!(
        CloudEnvironment::parse("Production"),
        Err("unknown Cloud environment: Production".to_owned())
    );
}

#[test]
fn session_states_render_and_decode_as_snake_case() {
    for (state, token) in [
        (AccountSessionState::Active, "active"),
        (AccountSessionState::Pending, "pending"),
        (AccountSessionState::Revoked, "revoked"),
    ] {
        assert_eq!(state.as_str(), token);
        assert_eq!(
            serde_json::from_str::<AccountSessionState>(&format!("\"{token}\"")).unwrap(),
            state
        );
    }
    assert!(serde_json::from_str::<AccountSessionState>("\"expired\"").is_err());
}

#[test]
fn only_timeout_and_unavailable_are_retryable() {
    for error in [
        AccountError::Timeout,
        AccountError::Unavailable,
        AccountError::DeviceNotRegistered,
    ] {
        assert!(error.is_retryable(), "{error} should be retryable");
    }
    for error in [
        AccountError::Unauthorized,
        AccountError::Protocol,
        AccountError::InvalidInput("bad".to_owned()),
    ] {
        assert!(!error.is_retryable(), "{error} must not be retryable");
    }
}

#[test]
fn origin_validation_pins_secure_and_loopback_rules() {
    // The shared grammar is pinned by whalerein-endpoint's vector suite; this
    // keeps the account client's public wrapper on a representative sample.
    let accepted = [
        "https://app.whalerein.com",
        "https://app.whalerein.com:8443/base",
        "http://127.0.0.1",
        "http://localhost:8080",
        "http://[::1]:8080",
    ];
    let rejected = [
        "http://app.whalerein.com",
        "http://user@127.0.0.1:8080",
        "https://user@app.whalerein.com",
        "https://app.whalerein.com:0",
        "https://app.whalerein.com?x=1",
        "ftp://app.whalerein.com",
        "mailto:ops@whalerein.com",
        "https:///app.whalerein.com",
        "https://\\app.whalerein.com",
        "https://app.whalerein.com@evil.example",
        "https://\tapp.whalerein.com",
    ];
    for value in accepted {
        let origin = parse_api_origin(value).unwrap_or_else(|error| {
            panic!("rejected accepted origin {value:?}: {error}");
        });
        assert_eq!(origin.path(), "/", "accepted origin {value} must normalize");
    }
    for value in rejected {
        assert!(
            matches!(parse_api_origin(value), Err(AccountError::InvalidInput(_))),
            "accepted {value}"
        );
    }
    let base = parse_api_origin("https://app.whalerein.com:8443/base").unwrap();
    assert_eq!(base.as_str(), "https://app.whalerein.com:8443/");
    assert!(has_explicit_authority("https://app.whalerein.com:8443"));
    for value in [
        "https:///app.whalerein.com",
        "https://\\app.whalerein.com",
        "https://app.whalerein.com@evil.example",
    ] {
        assert!(
            !has_explicit_authority(value),
            "accepted raw authority {value:?}"
        );
    }
}

#[test]
fn account_api_construction_applies_origin_validation() {
    install_crypto_provider();
    let loopback = Url::parse("http://127.0.0.1:8080").unwrap();
    assert!(AccountApi::new(reqwest::Client::new(), loopback).is_ok());
    let insecure = Url::parse("http://app.whalerein.com").unwrap();
    assert!(matches!(
        AccountApi::new(reqwest::Client::new(), insecure),
        Err(AccountError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn account_api_normalizes_base_path_origins_before_joining_endpoints() {
    for suffix in ["/base", "/base/"] {
        let (origin, request) = respond_once("200 OK", "", br#"{"sessions":[]}"#.to_vec()).await;
        let base = Url::parse(&format!("{origin}{suffix}")).unwrap();
        assert!(api(base).sessions("token-value").await.unwrap().is_empty());
        let request = request.recv().unwrap();
        assert_eq!(
            request.lines().next().unwrap(),
            "GET /api/v1/client/sessions HTTP/1.1",
            "base path origin {suffix} must resolve from the origin root"
        );
    }
}

#[test]
fn session_identifier_validation_bounds_the_url_path_segment() {
    for value in ["a", "A0-_", &"a".repeat(128)] {
        assert!(valid_session_id(value), "rejected {value:?}");
    }
    let too_long = "a".repeat(129);
    for value in [
        "",
        too_long.as_str(),
        "a/b",
        "a.b",
        "a b",
        "a%2f",
        "séance",
        "a:b",
        "a\n",
    ] {
        assert!(!valid_session_id(value), "accepted {value:?}");
    }
}

#[test]
fn session_validation_rejects_expiry_boundary_and_bad_ids() {
    assert!(validate_session("session_1", 10, 5).is_ok());
    assert!(validate_session("session_1", 6, 5).is_ok());
    // Expiring exactly now is already unusable.
    assert!(matches!(
        validate_session("session_1", 5, 5),
        Err(AccountError::SessionExpired)
    ));
    assert!(matches!(
        validate_session("session_1", 4, 5),
        Err(AccountError::SessionExpired)
    ));
    assert!(matches!(
        validate_session("../escape", 10, 5),
        Err(AccountError::Protocol)
    ));
    assert!(matches!(
        validate_session("", 10, 5),
        Err(AccountError::Protocol)
    ));
    let long_id = "a".repeat(128);
    assert!(validate_session(&long_id, 10, 5).is_ok());
    let too_long = "a".repeat(129);
    assert!(matches!(
        validate_session(&too_long, 10, 5),
        Err(AccountError::Protocol)
    ));
}

#[tokio::test]
async fn me_decodes_a_session_and_sends_the_bearer_credential() {
    let body = br#"{"sessionId":"session_1","expiresAt":1700000000,"account":{"id":"account_1","email":"owner@example.test"},"workspace":{"id":"workspace_1"}}"#
        .to_vec();
    let (origin, request) = respond_once("200 OK", "", body).await;

    let session = api(origin).me("token-value").await.unwrap();
    assert_eq!(session.session_id, "session_1");
    assert_eq!(session.expires_at, 1_700_000_000);
    assert_eq!(session.account.account.id, "account_1");
    assert_eq!(session.account.account.email, "owner@example.test");
    // Optional identity claims default to empty rather than failing the call.
    assert_eq!(session.account.account.issuer, "");
    assert_eq!(session.account.account.subject, "");
    assert_eq!(session.account.workspace.id, "workspace_1");

    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "GET /api/v1/client/me HTTP/1.1"
    );
    assert_eq!(
        header_value(&request, "authorization"),
        Some("Bearer token-value")
    );
}

#[tokio::test]
async fn sessions_decodes_the_listing() {
    let body = br#"{"sessions":[
        {"sessionId":"session_1","instanceId":"instance_1","expiresAt":1700000001,"state":"active"},
        {"sessionId":"session_2","instanceId":"instance_2","expiresAt":1700000002,"state":"revoked"}
    ]}"#
    .to_vec();
    let (origin, request) = respond_once("200 OK", "", body).await;

    let sessions = api(origin).sessions("token-value").await.unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].session_id, "session_1");
    assert_eq!(sessions[0].instance_id, "instance_1");
    assert_eq!(sessions[0].expires_at, 1_700_000_001);
    assert_eq!(sessions[0].state, AccountSessionState::Active);
    assert_eq!(sessions[1].session_id, "session_2");
    assert_eq!(sessions[1].state, AccountSessionState::Revoked);

    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "GET /api/v1/client/sessions HTTP/1.1"
    );
    assert_eq!(
        header_value(&request, "authorization"),
        Some("Bearer token-value")
    );
}

#[tokio::test]
async fn revoke_session_posts_the_scoped_path_and_decodes_202() {
    let (origin, request) =
        respond_once("202 Accepted", "", br#"{"state":"revoked"}"#.to_vec()).await;

    let state = api(origin)
        .revoke_session("token-value", "session_1")
        .await
        .unwrap();
    assert_eq!(state, AccountSessionState::Revoked);

    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "POST /api/v1/client/sessions/session_1/revoke HTTP/1.1"
    );
    assert_eq!(
        header_value(&request, "authorization"),
        Some("Bearer token-value")
    );
}

#[tokio::test]
async fn revoke_session_rejects_an_invalid_identifier_before_connecting() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let api = api(origin);
    let too_long = "a".repeat(129);
    for session_id in ["", "../escape", "session/1", too_long.as_str()] {
        let error = api
            .revoke_session("token-value", session_id)
            .await
            .unwrap_err();
        assert!(
            matches!(error, AccountError::InvalidInput(_)),
            "unexpected error for {session_id:?}: {error}"
        );
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "an invalid session identifier must not open a connection"
    );
}

#[tokio::test]
async fn revoke_session_resolves_a_not_found_session_as_already_revoked() {
    // Revocation is idempotent: Central answers `session_not_found` for a
    // session row that no longer exists (for example after the retention sweep
    // removed an expired session that a stale listing still showed). The
    // session is already unusable, so retrying can never change the answer and
    // the shared client reports the terminal state instead of a retryable
    // transport failure.
    let (origin, request) = respond_once(
        "404 Not Found",
        "",
        br#"{"code":"session_not_found"}"#.to_vec(),
    )
    .await;

    let state = api(origin)
        .revoke_session("token-value", "session_1")
        .await
        .expect("a session Cloud no longer knows is already revoked");
    assert_eq!(state, AccountSessionState::Revoked);

    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "POST /api/v1/client/sessions/session_1/revoke HTTP/1.1"
    );
}

#[tokio::test]
async fn revoke_session_keeps_an_unlabelled_not_found_retryable() {
    // Only the documented `session_not_found` answer is a definitive
    // revocation result. A 404 without that problem code (wrong base path,
    // proxy error page) must stay a retryable service failure instead of
    // masquerading as a successful revocation.
    let (origin, _request) =
        respond_once("404 Not Found", "", b"<html>not found</html>".to_vec()).await;
    let error = api(origin)
        .revoke_session("token-value", "session_1")
        .await
        .expect_err("an unlabelled 404 must not resolve a revocation");
    assert!(
        matches!(error, AccountError::Unavailable),
        "unlabelled 404 mapped to {error}"
    );
    assert!(error.is_retryable());
}

#[tokio::test]
async fn non_success_statuses_map_to_the_scoped_error_taxonomy() {
    let session = br#"{"sessionId":"session_1","expiresAt":1,"account":{"id":"a","email":"e"},"workspace":{"id":"w"}}"#
        .to_vec();
    let cases: &[(&str, Vec<u8>, &str)] = &[
        // The body code wins over the status.
        (
            "403 Forbidden",
            br#"{"code":"client_upgrade_required"}"#.to_vec(),
            "protocol",
        ),
        // A 426 is a protocol break even without the sentinel code.
        (
            "426 Upgrade Required",
            br#"{"code":"other"}"#.to_vec(),
            "protocol",
        ),
        (
            "401 Unauthorized",
            br#"{"code":"unauthenticated"}"#.to_vec(),
            "unauthorized",
        ),
        (
            "403 Forbidden",
            br#"{"code":"forbidden"}"#.to_vec(),
            "unauthorized",
        ),
        (
            "408 Request Timeout",
            br#"{"code":"timeout"}"#.to_vec(),
            "timeout",
        ),
        ("504 Gateway Timeout", b"{}".to_vec(), "timeout"),
        (
            "500 Internal Server Error",
            br#"{"code":"internal"}"#.to_vec(),
            "unavailable",
        ),
        // An undecodable error body falls back to the status mapping.
        (
            "503 Service Unavailable",
            b"<html>not json</html>".to_vec(),
            "unavailable",
        ),
        // Only 200 and 202 are success, so another 2xx is an unusable answer.
        ("201 Created", session, "unavailable"),
    ];

    for (status_line, body, expected) in cases {
        let (origin, _request) = respond_once(status_line, "", body.clone()).await;
        let error = api(origin)
            .me("token-value")
            .await
            .err()
            .expect("request must fail");
        assert_eq!(
            error_kind(&error),
            *expected,
            "status {status_line} mapped to {error}"
        );
        assert_eq!(
            error.is_retryable(),
            matches!(*expected, "timeout" | "unavailable"),
            "retryability drifted for status {status_line}"
        );
    }
}

#[tokio::test]
async fn success_status_with_malformed_payload_maps_to_protocol() {
    let payloads: &[Vec<u8>] = &[
        Vec::new(),
        b"{not json".to_vec(),
        br#"{"sessionId":"session_1"}"#.to_vec(),
    ];
    for payload in payloads {
        let (origin, _request) = respond_once("200 OK", "", payload.clone()).await;
        let error = api(origin)
            .me("token-value")
            .await
            .err()
            .expect("request must fail");
        assert!(
            matches!(error, AccountError::Protocol),
            "payload {payload:?} mapped to {error}"
        );
    }
}

#[tokio::test]
async fn body_limit_is_enforced_exactly_at_max_body() {
    // Valid JSON padded with whitespace: only the body limit can reject it.
    let mut at_limit = br#"{"sessions":[]}"#.to_vec();
    at_limit.resize(MAX_BODY, b' ');
    let (origin, _request) = respond_once("200 OK", "", at_limit).await;
    assert!(api(origin)
        .sessions("token-value")
        .await
        .unwrap()
        .is_empty());

    let mut over_limit = br#"{"sessions":[]}"#.to_vec();
    over_limit.resize(MAX_BODY + 1, b' ');
    let (origin, _request) = respond_once("200 OK", "", over_limit).await;
    let error = api(origin).sessions("token-value").await.unwrap_err();
    assert!(
        matches!(error, AccountError::Protocol),
        "a body over MAX_BODY must not decode: {error}"
    );
}

#[tokio::test]
async fn a_slow_response_maps_to_timeout() {
    install_crypto_provider();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut stream).await;
        // Hold the response past the client deadline.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(100))
        .build()
        .unwrap();
    let api = AccountApi::new(client, origin).unwrap();

    let error = api
        .me("token-value")
        .await
        .err()
        .expect("request must fail");
    assert!(
        matches!(error, AccountError::Timeout),
        "slow response mapped to {error}"
    );
    server.abort();
}

#[tokio::test]
async fn a_refused_connection_maps_to_unavailable() {
    install_crypto_provider();
    // Bind then drop so the port is closed for the duration of the test.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let origin = Url::parse(&format!("http://{address}")).unwrap();
    let api = AccountApi::new(reqwest::Client::new(), origin).unwrap();

    let error = api
        .me("token-value")
        .await
        .err()
        .expect("request must fail");
    assert!(
        matches!(error, AccountError::Unavailable),
        "refused connection mapped to {error}"
    );
}

// -- Device push / Live Activity routes (Phase 2 §1.4) ---------------------

use whalerein_cloud_account::push::{
    valid_push_token, valid_route_key, LiveActivityRegistration, PushEnvironment, PushPlatform,
    PushPreferences, PushRegistration,
};

fn preferences() -> PushPreferences {
    PushPreferences {
        alerts_enabled: true,
        approvals_enabled: true,
        completion_enabled: false,
        live_activities_enabled: true,
    }
}

fn registration(device_token: &str) -> PushRegistration {
    PushRegistration {
        platform: PushPlatform::Ios,
        bundle_id: "com.whalerein.ios".to_owned(),
        apns_env: PushEnvironment::Sandbox,
        device_token: device_token.to_owned(),
        push_to_start_token: Some(valid_push_start_token()),
        preferences: preferences(),
    }
}

fn bad_bundle_registration() -> PushRegistration {
    let mut registration = registration(&valid_device_token());
    registration.bundle_id = "bad bundle".to_owned();
    registration
}

fn valid_device_token() -> String {
    "0011aabb".repeat(4)
}

fn valid_push_start_token() -> String {
    "c0ffee00".repeat(4)
}

fn valid_activity_token() -> String {
    "0011aabbccddeeff".repeat(2)
}

fn request_body(request: &str) -> serde_json::Value {
    let (head, body) = request
        .split_once("\r\n\r\n")
        .expect("request must carry a header block");
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/json"),
        "push routes must post JSON: {head}"
    );
    serde_json::from_str(body).expect("request body must be JSON")
}

#[test]
fn push_token_grammar_is_lowercase_hexadecimal() {
    assert!(valid_push_token("abcdef0123456789abcdef0123456789"));
    assert!(valid_push_token(&"a".repeat(32)));
    assert!(valid_push_token(&"a".repeat(512)));
    assert!(!valid_push_token(&"a".repeat(30)));
    assert!(!valid_push_token(&"a".repeat(514)));
    assert!(!valid_push_token(""));
    assert!(!valid_push_token("ABCDEF"));
    assert!(!valid_push_token("abc"));
    assert!(!valid_push_token("zz"));
    assert!(valid_route_key(&"a".repeat(32)));
    assert!(!valid_route_key(&"a".repeat(31)));
    assert!(!valid_route_key(&"A".repeat(32)));
}

#[test]
fn registration_debug_redacts_tokens() {
    let registration = registration(&valid_device_token());
    let rendered = format!("{registration:?}");
    assert!(!rendered.contains(&valid_device_token()), "{rendered}");
    assert!(!rendered.contains(&valid_push_start_token()), "{rendered}");
    assert!(rendered.contains("present"));

    let activity = LiveActivityRegistration {
        host_id: "host-1".to_owned(),
        route_key: "b".repeat(32),
        activity_token: valid_activity_token(),
        started_at_unix_ms: 7,
    };
    let rendered = format!("{activity:?}");
    assert!(!rendered.contains(&valid_activity_token()));
    assert!(rendered.contains("present"));
}

#[tokio::test]
async fn put_push_token_posts_the_camel_case_contract() {
    let (origin, request) = respond_once("204 No Content", "", Vec::new()).await;
    api(origin)
        .put_push_token(
            "session-bearer",
            "device_1",
            &registration(&valid_device_token()),
        )
        .await
        .expect("204 is the documented success");

    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "PUT /api/v1/devices/device_1/push-token HTTP/1.1"
    );
    assert_eq!(
        header_value(&request, "authorization"),
        Some("Bearer session-bearer")
    );
    let body = request_body(&request);
    assert_eq!(body["platform"], "ios");
    assert_eq!(body["bundleId"], "com.whalerein.ios");
    assert_eq!(body["apnsEnv"], "sandbox");
    assert_eq!(body["deviceToken"], valid_device_token());
    assert_eq!(body["pushToStartToken"], valid_push_start_token());
    assert_eq!(body["preferences"]["alertsEnabled"], true);
    assert_eq!(body["preferences"]["approvalsEnabled"], true);
    assert_eq!(body["preferences"]["completionEnabled"], false);
    assert_eq!(body["preferences"]["liveActivitiesEnabled"], true);
}

#[tokio::test]
async fn delete_push_token_uses_the_device_route_and_bearer() {
    let (origin, request) = respond_once("204 No Content", "", Vec::new()).await;
    api(origin)
        .delete_push_token("session-bearer", "device_1")
        .await
        .unwrap();
    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "DELETE /api/v1/devices/device_1/push-token HTTP/1.1"
    );
    assert_eq!(
        header_value(&request, "authorization"),
        Some("Bearer session-bearer")
    );
}

#[tokio::test]
async fn live_activity_routes_bind_and_unbind_the_single_focus() {
    let (origin, request) = respond_once("204 No Content", "", Vec::new()).await;
    let binding = LiveActivityRegistration {
        host_id: "host-1".to_owned(),
        route_key: "c".repeat(32),
        activity_token: valid_activity_token(),
        started_at_unix_ms: 1_798_092_000_000,
    };
    api(origin)
        .put_live_activity("session-bearer", "device_1", &binding)
        .await
        .unwrap();
    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "PUT /api/v1/devices/device_1/live-activity HTTP/1.1"
    );
    let body = request_body(&request);
    assert_eq!(body["hostId"], "host-1");
    assert_eq!(body["routeKey"], "c".repeat(32));
    assert_eq!(body["activityToken"], valid_activity_token());
    assert_eq!(body["startedAtUnixMs"], 1_798_092_000_000_i64);

    let (origin, request) = respond_once("204 No Content", "", Vec::new()).await;
    api(origin)
        .delete_live_activity("session-bearer", "device_1")
        .await
        .unwrap();
    let request = request.recv().unwrap();
    assert_eq!(
        request.lines().next().unwrap(),
        "DELETE /api/v1/devices/device_1/live-activity HTTP/1.1"
    );
}

#[tokio::test]
async fn push_rejections_map_to_the_scoped_error_taxonomy() {
    let cases: &[(&str, &str)] = &[
        ("401 Unauthorized", "unauthorized"),
        ("403 Forbidden", "unauthorized"),
        ("404 Not Found", "not_found"),
        ("400 Bad Request", "invalid_input"),
        ("422 Unprocessable Entity", "invalid_input"),
        ("408 Request Timeout", "timeout"),
        ("504 Gateway Timeout", "timeout"),
        ("503 Service Unavailable", "unavailable"),
    ];
    for (status_line, expected) in cases {
        let (origin, _request) = respond_once(status_line, "", b"{}".to_vec()).await;
        let error = api(origin)
            .delete_push_token("session-bearer", "device_1")
            .await
            .expect_err("rejected status must be an error");
        assert_eq!(error_kind(&error), *expected, "{status_line}");
    }
}

/// Cloud's BUG-022 Host-removal fence refuses a late Live Activity bind with
/// `403 {"code":"host_not_authorized"}`. That is a definitive rejection of the
/// push intent, not a dead/unauthorized App session, so every push route must
/// classify it as `invalid_input` (which Core settles as `rejected`). A bare
/// 403 or one carrying another problem code keeps the authentication taxonomy
/// so revoked/disabled sessions are handled exactly as before.
#[tokio::test]
async fn host_not_authorized_push_refusals_are_definitive_not_unauthorized() {
    let refusal =
        br#"{"code":"host_not_authorized","error":"Host is not served by this node"}"#.to_vec();
    let registration = registration(&valid_device_token());
    let binding = LiveActivityRegistration {
        host_id: "host-1".to_owned(),
        route_key: "c".repeat(32),
        activity_token: valid_activity_token(),
        started_at_unix_ms: 1_798_092_000_000,
    };

    let (origin, _request) = respond_once("403 Forbidden", "", refusal.clone()).await;
    let error = api(origin)
        .put_push_token("session-bearer", "device_1", &registration)
        .await
        .expect_err("host_not_authorized must be an error");
    assert_eq!(error_kind(&error), "invalid_input", "put_push_token");

    let (origin, _request) = respond_once("403 Forbidden", "", refusal.clone()).await;
    let error = api(origin)
        .delete_push_token("session-bearer", "device_1")
        .await
        .expect_err("host_not_authorized must be an error");
    assert_eq!(error_kind(&error), "invalid_input", "delete_push_token");

    let (origin, _request) = respond_once("403 Forbidden", "", refusal.clone()).await;
    let error = api(origin)
        .put_live_activity("session-bearer", "device_1", &binding)
        .await
        .expect_err("host_not_authorized must be an error");
    assert_eq!(error_kind(&error), "invalid_input", "put_live_activity");

    let (origin, _request) = respond_once("403 Forbidden", "", refusal).await;
    let error = api(origin)
        .delete_live_activity("session-bearer", "device_1")
        .await
        .expect_err("host_not_authorized must be an error");
    assert_eq!(error_kind(&error), "invalid_input", "delete_live_activity");

    for body in [b"{}".to_vec(), br#"{"code":"forbidden"}"#.to_vec()] {
        let (origin, _request) = respond_once("403 Forbidden", "", body.clone()).await;
        let error = api(origin)
            .delete_push_token("session-bearer", "device_1")
            .await
            .expect_err("bare 403 must stay unauthorized");
        assert_eq!(
            error_kind(&error),
            "unauthorized",
            "403 without the host refusal code keeps the auth taxonomy: {}",
            String::from_utf8_lossy(&body)
        );
    }
}

#[tokio::test]
async fn push_routes_accept_wire_valid_identifiers_and_percent_encode_device_path() {
    let device_id = format!("iphone.alice:1?tag=a%20&{}", "d".repeat(150));
    assert!(device_id.len() > 128 && device_id.len() <= 200);
    let host_id = format!("studio.mac~{}", "h".repeat(160));
    assert!(host_id.len() > 128 && host_id.len() <= 200);

    let (origin, request) = respond_once("204 No Content", "", Vec::new()).await;
    let binding = LiveActivityRegistration {
        host_id: host_id.clone(),
        route_key: "c".repeat(32),
        activity_token: valid_activity_token(),
        started_at_unix_ms: 1_798_092_000_000,
    };
    api(origin)
        .put_live_activity("session-bearer", &device_id, &binding)
        .await
        .expect(
            "WIRE.md routing identifiers up to 200 bytes with dots/colons/query chars must succeed",
        );
    let request = request.recv().unwrap();
    let expected_segment = format!("iphone.alice%3A1%3Ftag%3Da%2520%26{}", "d".repeat(150));
    assert_eq!(
        request.lines().next().unwrap(),
        format!("PUT /api/v1/devices/{expected_segment}/live-activity HTTP/1.1")
    );
}

#[tokio::test]
async fn push_invalid_inputs_never_open_a_connection() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let api = api(origin);
    for device_id in [
        "",
        ".",
        "..",
        "../escape",
        "device/1",
        "device|1",
        "a".repeat(201).as_str(),
    ] {
        let error = api
            .delete_push_token("session-bearer", device_id)
            .await
            .expect_err("invalid device id must fail");
        assert!(matches!(error, AccountError::InvalidInput(_)));
    }
    for bad_host in [
        "",
        ".",
        "..",
        "host:1",
        "host/1",
        "host|1",
        "h".repeat(201).as_str(),
    ] {
        let bad_activity = LiveActivityRegistration {
            host_id: bad_host.to_owned(),
            route_key: "c".repeat(32),
            activity_token: valid_activity_token(),
            started_at_unix_ms: 1,
        };
        let error = api
            .put_live_activity("session-bearer", "device_1", &bad_activity)
            .await
            .expect_err("invalid host id must fail");
        assert!(
            matches!(error, AccountError::InvalidInput(_)),
            "accepted bad host_id: {bad_host}"
        );
    }
    for bad in [
        registration(""),
        registration("UPPER"),
        registration("abc"),
        registration("aabb"),
        registration(&"a".repeat(30)),
        bad_bundle_registration(),
        {
            let mut registration = registration(&valid_device_token());
            registration.bundle_id = "com.example_app".to_owned();
            registration
        },
        {
            let mut registration = registration(&valid_device_token());
            registration.bundle_id = "-leading.example".to_owned();
            registration
        },
        {
            let mut registration = registration(&valid_device_token());
            registration.bundle_id = "ab".to_owned();
            registration
        },
        {
            let mut registration = registration(&valid_device_token());
            registration.bundle_id = format!("a{}", "b".repeat(200));
            registration
        },
    ] {
        let error = api
            .put_push_token("session-bearer", "device_1", &bad)
            .await
            .expect_err("invalid registration must fail");
        assert!(matches!(error, AccountError::InvalidInput(_)));
    }
    let activity = LiveActivityRegistration {
        host_id: "host-1".to_owned(),
        route_key: "short".to_owned(),
        activity_token: valid_activity_token(),
        started_at_unix_ms: 1,
    };
    let error = api
        .put_live_activity("session-bearer", "device_1", &activity)
        .await
        .expect_err("invalid route key must fail");
    assert!(matches!(error, AccountError::InvalidInput(_)));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "invalid push input must not open a connection"
    );
}

#[tokio::test]
async fn push_404_distinguishes_registration_race_from_revocation() {
    let reg = registration(&valid_device_token());

    let (origin, _) = respond_once(
        "404 Not Found",
        "Content-Type: application/json\r\n",
        br#"{"code":"device_not_found","error":"not registered yet"}"#.to_vec(),
    )
    .await;
    let error = api(origin)
        .put_push_token("session-bearer", "device_1", &reg)
        .await
        .expect_err("device_not_found must error");
    assert_eq!(error_kind(&error), "device_not_registered");
    assert!(
        error.is_retryable(),
        "device_not_found is a registration race and must stay retryable"
    );

    let (origin, _) = respond_once(
        "404 Not Found",
        "Content-Type: application/json\r\n",
        br#"{"code":"device_revoked","error":"revoked"}"#.to_vec(),
    )
    .await;
    let error = api(origin)
        .put_push_token("session-bearer", "device_1", &reg)
        .await
        .expect_err("device_revoked must error");
    assert_eq!(error_kind(&error), "not_found");
    assert!(
        !error.is_retryable(),
        "device_revoked is terminal and must not retry"
    );
}

/// the 404 taxonomy differs by write intent. A `PUT` registration may
/// race pairing committing the client installation row, so
/// `device_not_found`/`client_not_found` stays retryable. A `DELETE` against an
/// absent installation already has its intended end state (idempotent success)
/// for both the push-token and Live Activity routes. An existing revoked row
/// (`device_revoked`) remains a terminal `NotFound` on every route.
#[tokio::test]
async fn push_404_taxonomy_delete_absent_is_success_while_put_stays_retryable() {
    let reg = registration(&valid_device_token());
    let binding = LiveActivityRegistration {
        host_id: "host-1".to_owned(),
        route_key: "c".repeat(32),
        activity_token: valid_activity_token(),
        started_at_unix_ms: 1_798_092_000_000,
    };
    let json_header = "Content-Type: application/json\r\n";

    for code in ["device_not_found", "client_not_found"] {
        let body = format!(r#"{{"code":"{code}","error":"not registered yet"}}"#).into_bytes();

        // DELETE is idempotent: an absent client row already satisfies it.
        let (origin, _) = respond_once("404 Not Found", json_header, body.clone()).await;
        api(origin)
            .delete_push_token("session-bearer", "device_1")
            .await
            .unwrap_or_else(|error| {
                panic!("{code}: DELETE push-token against an absent device must settle: {error:?}")
            });
        let (origin, _) = respond_once("404 Not Found", json_header, body.clone()).await;
        api(origin)
            .delete_live_activity("session-bearer", "device_1")
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "{code}: DELETE live-activity against an absent device must settle: {error:?}"
                )
            });

        // PUT registration still treats an absent row as a retryable race.
        let (origin, _) = respond_once("404 Not Found", json_header, body.clone()).await;
        let error = api(origin)
            .put_push_token("session-bearer", "device_1", &reg)
            .await
            .expect_err("device_not_found on PUT must error");
        assert_eq!(error_kind(&error), "device_not_registered", "{code}");
        assert!(
            error.is_retryable(),
            "{code} on PUT push-token is a registration race and must stay retryable"
        );
        let (origin, _) = respond_once("404 Not Found", json_header, body).await;
        let error = api(origin)
            .put_live_activity("session-bearer", "device_1", &binding)
            .await
            .expect_err("device_not_found on live-activity PUT must error");
        assert_eq!(error_kind(&error), "device_not_registered", "{code}");
        assert!(
            error.is_retryable(),
            "{code} on PUT live-activity is a registration race and must stay retryable"
        );
    }

    let revoked = br#"{"code":"device_revoked","error":"revoked"}"#.to_vec();
    for route in [
        "put-token",
        "put-live-activity",
        "delete-token",
        "delete-live-activity",
    ] {
        let (origin, _) = respond_once("404 Not Found", json_header, revoked.clone()).await;
        let api = api(origin);
        let error = match route {
            "put-token" => api
                .put_push_token("session-bearer", "device_1", &reg)
                .await
                .expect_err("device_revoked on PUT push-token must error"),
            "put-live-activity" => api
                .put_live_activity("session-bearer", "device_1", &binding)
                .await
                .expect_err("device_revoked on PUT live-activity must error"),
            "delete-token" => api
                .delete_push_token("session-bearer", "device_1")
                .await
                .expect_err("device_revoked on DELETE push-token must error"),
            _ => api
                .delete_live_activity("session-bearer", "device_1")
                .await
                .expect_err("device_revoked on DELETE live-activity must error"),
        };
        assert_eq!(error_kind(&error), "not_found", "{route}");
        assert!(
            !error.is_retryable(),
            "{route}: device_revoked is terminal on every push route"
        );
    }
}
