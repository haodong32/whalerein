use super::*;
use crate::api::test_support::{MockResponse, MockServer};
use std::sync::{Arc, Mutex};
use whalerein_proto::{ErrorResponse, HostDirectory};

#[tokio::test]
async fn host_directory_uses_only_the_invitation_bearer() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let server = MockServer::start(Arc::new(move |request| {
        captured.lock().unwrap().push(request);
        MockResponse::json(
            200,
            &HostDirectory {
                host_id: "host-1".into(),
                display_name: "Studio Mac".into(),
                os_family: "macos".into(),
            },
        )
    }))
    .await;
    let sink = Arc::new(crate::diagnostics::journal::CapturingSink::default());
    let mut client = AccessClient::with_trust(
        server.url(),
        Some("device-token".into()),
        None,
        None,
        Arc::new(Diagnostics::new(Some(sink.clone()))),
    )
    .unwrap();
    client.set_directory_timeout(Duration::from_millis(500));
    let preview = client
        .host_directory(server.url().as_str(), "host-1", "invitation-token")
        .await
        .unwrap();
    assert_eq!(preview.display_name, "Studio Mac");
    assert_eq!(preview.os_family, "macos");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].path, "/v1/hosts/host-1/directory");
    assert_eq!(
        seen[0].headers.get("authorization").unwrap(),
        "Bearer invitation-token"
    );
    let events = sink.0.lock().unwrap();
    let logged = serde_json::to_string(&*events).unwrap();
    assert!(!logged.contains("invitation-token"));
    assert!(!logged.contains("device-token"));
    assert!(!logged.contains("Studio Mac"));
    assert!(!logged.contains("macos"));
}

#[tokio::test]
async fn host_directory_drops_invalid_fields_without_failing() {
    let server = MockServer::start(Arc::new(|_| {
        MockResponse::json(
            200,
            &HostDirectory {
                host_id: "host-1".into(),
                display_name: "x".repeat(MAX_DIRECTORY_DISPLAY_NAME_CHARS + 1),
                os_family: "mac\u{0}os".into(),
            },
        )
    }))
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let preview = client
        .host_directory(server.url().as_str(), "host-1", "invitation-token")
        .await
        .unwrap();
    assert_eq!(preview.display_name, "");
    assert_eq!(preview.os_family, "");
}

#[tokio::test]
async fn host_directory_failures_are_errors_not_panics() {
    let unavailable = MockServer::start(Arc::new(|_| {
        MockResponse::json(
            404,
            &ErrorResponse {
                code: ErrorCode::NotFound as i32,
                message: "not found".into(),
                ..Default::default()
            },
        )
    }))
    .await;
    let client = AccessClient::new(unavailable.url(), None).unwrap();
    let error = client
        .host_directory(unavailable.url().as_str(), "host-1", "invitation-token")
        .await
        .unwrap_err();
    assert_eq!(error.status, Some(404));

    let malformed = MockServer::start(Arc::new(|_| MockResponse {
        status: 200,
        body: b"{not-protojson".to_vec(),
        delay_ms: 0,
    }))
    .await;
    let client = AccessClient::new(malformed.url(), None).unwrap();
    let error = client
        .host_directory(malformed.url().as_str(), "host-1", "invitation-token")
        .await
        .unwrap_err();
    assert_eq!(error.kind, AccessErrorKind::Protocol);
}

#[tokio::test]
async fn host_directory_timeout_is_bounded() {
    let server = MockServer::start(Arc::new(|_| MockResponse {
        status: 200,
        body: serde_json::to_vec(&HostDirectory {
            host_id: "host-1".into(),
            display_name: "late".into(),
            os_family: "macos".into(),
        })
        .unwrap(),
        delay_ms: 2_000,
    }))
    .await;
    let mut client = AccessClient::new(server.url(), None).unwrap();
    client.set_directory_timeout(Duration::from_millis(50));
    let started = std::time::Instant::now();
    let error = client
        .host_directory(server.url().as_str(), "host-1", "invitation-token")
        .await
        .unwrap_err();
    assert!(error.is_retryable_transport());
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn host_directory_refuses_a_foreign_origin() {
    let server = MockServer::start(Arc::new(|_| MockResponse::empty(200))).await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let error = client
        .host_directory("http://127.0.0.1:1", "host-1", "invitation-token")
        .await
        .unwrap_err();
    assert_eq!(error.kind, AccessErrorKind::Protocol);
}
