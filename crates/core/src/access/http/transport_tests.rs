use super::*;
use crate::api::test_support::{MockResponse, MockServer};
use std::sync::{Arc, Mutex};
use whalerein_proto::{
    ErrorCode, ErrorResponse, HostList, HostRequest, OnlineStatus, PairingClaimRequest,
    PairingClaimResponse, RequestState,
};

fn request() -> HostRequest {
    HostRequest {
        request_id: "r-1".into(),
        host_id: "h-1".into(),
        device_id: "d-1".into(),
        kind: whalerein_proto::RequestKind::Query as i32,
        trace_id: "trace-1".into(),
        protocol_version: 1,
        channel_id: "chan".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn sends_expected_wire_paths_headers_and_bodies() {
    const REQUEST_ID: &str = "00000000000000000000000000000001";
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler_seen = seen.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        handler_seen.lock().unwrap().push((
            mock.method.clone(),
            mock.path.clone(),
            mock.headers.clone(),
            mock.body.clone(),
        ));
        match (mock.method.as_str(), mock.path.as_str()) {
            ("GET", "/v1/hosts") => MockResponse::json(
                200,
                &HostList {
                    hosts: vec![whalerein_proto::HostInfo {
                        host_id: "h-1".into(),
                        online: true,
                        protocol_version: 1,
                        fingerprint: "f".into(),
                        ..Default::default()
                    }],
                },
            ),
            ("POST", "/v1/hosts/h-1/requests") => MockResponse::json(
                200,
                &whalerein_proto::RequestReceipt {
                    request_id: REQUEST_ID.into(),
                    status: OnlineStatus::Received as i32,
                    command_id: String::new(),
                    expires_at_unix_ms: 1,
                    error_code: 0,
                },
            ),
            ("POST", "/v1/requests/00000000000000000000000000000001/heartbeat") => {
                MockResponse::empty(204)
            }
            ("GET", "/v1/requests/00000000000000000000000000000001") => MockResponse::json(
                200,
                &RequestState {
                    request_id: REQUEST_ID.into(),
                    status: OnlineStatus::Succeeded as i32,
                    ..Default::default()
                },
            ),
            ("DELETE", "/v1/devices/d-1") => MockResponse::empty(204),
            ("POST", "/v1/pairing/claims") => MockResponse::json(
                200,
                &PairingClaimResponse {
                    claim_id: "claim".into(),
                    host_id: "h-1".into(),
                    device_token: "token".into(),
                    ..Default::default()
                },
            ),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let sink = Arc::new(crate::diagnostics::journal::CapturingSink::default());
    let client = AccessClient::with_trust(
        server.url(),
        Some("device-token".into()),
        None,
        None,
        Arc::new(Diagnostics::new(Some(sink.clone()))),
    )
    .unwrap();

    let hosts = client.list_hosts().await.unwrap();
    assert_eq!(hosts[0].host_id, "h-1");
    let outgoing = HostRequest {
        request_id: REQUEST_ID.into(),
        trace_id: client.trace_id().into(),
        ..request()
    };
    let receipt = client.submit_request("h-1", &outgoing).await.unwrap();
    assert_eq!(receipt.status, OnlineStatus::Received as i32);
    let state = client.get_request(REQUEST_ID).await.unwrap();
    client.heartbeat_request(REQUEST_ID).await.unwrap();
    assert_eq!(state.status, OnlineStatus::Succeeded as i32);
    client.delete_device("d-1").await.unwrap();
    let pairing_client = AccessClient::new(server.url(), None).unwrap();
    let claim = pairing_client
        .pair_claim(&PairingClaimRequest {
            claim_id: "claim".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(claim.device_token, "token");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 6);
    assert_eq!(seen[0].0, "GET");
    assert_eq!(seen[0].1, "/v1/hosts");
    assert_eq!(
        seen[0].2.get("authorization").unwrap(),
        "Bearer device-token"
    );
    let submitted: HostRequest = serde_json::from_slice(&seen[1].3).unwrap();
    assert_eq!(submitted.request_id, REQUEST_ID);
    assert_eq!(seen[1].2.get(TRACE_HEADER).unwrap(), client.trace_id());
    assert_eq!(seen[2].2.get(TRACE_HEADER).unwrap(), client.trace_id());
    assert_eq!(
        seen[3].1,
        "/v1/requests/00000000000000000000000000000001/heartbeat"
    );
    assert_eq!(seen[5].1, "/v1/pairing/claims");
    assert!(!seen[5].2.contains_key("authorization"));

    let events = sink.0.lock().unwrap();
    let request_events: Vec<_> = events
        .iter()
        .filter(|event| event["request_id"] == REQUEST_ID)
        .collect();
    assert_eq!(request_events.len(), 2);
    assert_eq!(request_events[0]["event"], "access_request_submitting");
    assert_eq!(request_events[0]["level"], "debug");
    assert_eq!(request_events[1]["event"], "access_request_accepted");
    assert_eq!(request_events[1]["level"], "info");
    assert_eq!(
        request_events[1]["status"],
        OnlineStatus::Received.as_str_name()
    );
    assert!(request_events
        .iter()
        .all(|event| event["trace_id"] == client.trace_id()));
    assert!(!serde_json::to_string(&*events)
        .unwrap()
        .contains("device-token"));
}

#[tokio::test]
async fn preserves_error_code_from_access_response() {
    let server = MockServer::start(Arc::new(|_| {
        MockResponse::json(
            409,
            &ErrorResponse {
                code: ErrorCode::PayloadDigestMismatch as i32,
                message: "digest".into(),
                ..Default::default()
            },
        )
    }))
    .await;
    let client = AccessClient::new(server.url(), None).unwrap();
    let error = client.get_request("r").await.unwrap_err();
    assert_eq!(error.status, Some(409));
    assert_eq!(error.code, Some(ErrorCode::PayloadDigestMismatch));
    assert_eq!(error.message, "digest");
    assert!(!error.is_retryable_transport());
    assert_eq!(error.to_string(), "digest");
}

fn poll_request() -> HostRequest {
    HostRequest {
        request_id: "r".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn request_diagnostics_keep_offline_receipts_and_exclude_mismatched_states() {
    const REQUEST_ID: &str = "00000000000000000000000000000001";
    let request = HostRequest {
        request_id: REQUEST_ID.into(),
        ..request()
    };
    let server = MockServer::start(Arc::new(|incoming| {
        if incoming.method == "POST" {
            return MockResponse::json(
                200,
                &RequestReceipt {
                    request_id: REQUEST_ID.into(),
                    status: OnlineStatus::HostOffline as i32,
                    ..Default::default()
                },
            );
        }
        MockResponse::json(
            200,
            &RequestState {
                request_id: REQUEST_ID.into(),
                host_id: "unexpected-host".into(),
                device_id: "d-1".into(),
                status: OnlineStatus::Succeeded as i32,
                ..Default::default()
            },
        )
    }))
    .await;
    let sink = Arc::new(crate::diagnostics::journal::CapturingSink::default());
    let client = AccessClient::with_trust(
        server.url(),
        None,
        None,
        None,
        Arc::new(Diagnostics::new(Some(sink.clone()))),
    )
    .unwrap();
    let receipt = client.submit_request("h-1", &request).await.unwrap();
    assert_eq!(receipt.status, OnlineStatus::HostOffline as i32);
    let error = client.wait_for_request(&request, false).await.unwrap_err();
    assert!(matches!(error, CoreError::Security(_)));
    let events = sink.0.lock().unwrap();
    let receipt_event = events
        .iter()
        .find(|event| event["event"] == "access_request_accepted")
        .unwrap();
    assert_eq!(
        receipt_event["status"],
        OnlineStatus::HostOffline.as_str_name()
    );
    assert!(!events
        .iter()
        .any(|event| event["event"] == "access_request_observed"));
    let mismatch = events.last().unwrap();
    assert_eq!(mismatch["event"], "request_state_mismatch");
    assert_eq!(mismatch["request_id"], REQUEST_ID);
    assert!(!serde_json::to_string(&*events)
        .unwrap()
        .contains("unexpected-host"));
}

#[tokio::test]
async fn polls_request_until_access_returns_terminal_status() {
    let calls = Arc::new(Mutex::new(0u32));
    let handler_calls = calls.clone();
    let server = MockServer::start(Arc::new(move |_| {
        let mut calls = handler_calls.lock().unwrap();
        *calls += 1;
        let status = if *calls < 3 {
            OnlineStatus::Received as i32
        } else {
            OnlineStatus::Succeeded as i32
        };
        MockResponse::json(
            200,
            &RequestState {
                request_id: "r".into(),
                status,
                ..Default::default()
            },
        )
    }))
    .await;
    let sink = Arc::new(crate::diagnostics::journal::CapturingSink::default());
    let mut client = AccessClient::with_trust(
        server.url(),
        None,
        None,
        None,
        Arc::new(Diagnostics::new(Some(sink.clone()))),
    )
    .unwrap();
    client.set_poll_timing(Duration::from_secs(5), Duration::from_millis(1));
    let state = client
        .wait_for_request(&poll_request(), false)
        .await
        .unwrap();
    assert_eq!(state.status, OnlineStatus::Succeeded as i32);
    assert_eq!(*calls.lock().unwrap(), 3);
    let events = sink.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "access_request_observed");
    assert_eq!(events[0]["polls"], 3);
    assert!(events[0].get("request_id").is_none());
}

#[tokio::test]
async fn reports_timeout_when_request_status_never_becomes_terminal() {
    let server = MockServer::start(Arc::new(|_| {
        MockResponse::json(
            200,
            &RequestState {
                request_id: "r".into(),
                status: OnlineStatus::Received as i32,
                ..Default::default()
            },
        )
    }))
    .await;
    let mut client = AccessClient::new(server.url(), None).unwrap();
    client.set_poll_timing(Duration::from_millis(20), Duration::from_millis(1));
    assert!(matches!(
        client.wait_for_request(&poll_request(), true).await,
        Err(CoreError::Timeout)
    ));
}

#[tokio::test]
async fn poll_diagnostics_report_recovery_only_after_a_successful_response() {
    let calls = Arc::new(Mutex::new(0u32));
    let seen = calls.clone();
    let server = MockServer::start(Arc::new(move |_| {
        let mut count = seen.lock().unwrap();
        *count += 1;
        if *count == 1 {
            return MockResponse {
                status: 0,
                body: Vec::new(),
                delay_ms: 0,
            };
        }
        MockResponse::json(
            200,
            &RequestState {
                request_id: "r".into(),
                status: OnlineStatus::Received as i32,
                ..Default::default()
            },
        )
    }))
    .await;
    let sink = Arc::new(crate::diagnostics::journal::CapturingSink::default());
    let mut client = AccessClient::with_trust(
        server.url(),
        None,
        None,
        None,
        Arc::new(Diagnostics::new(Some(sink.clone()))),
    )
    .unwrap();
    client.set_poll_timing(Duration::from_secs(5), Duration::from_millis(5));
    let result = tokio::time::timeout(
        Duration::from_millis(100),
        client.wait_for_request(&poll_request(), false),
    )
    .await;
    assert!(result.is_err());
    assert!(*calls.lock().unwrap() >= 2);
    {
        let mut events = sink.0.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "access_request_poll_failed");
        assert_eq!(events[0]["polls"], 1);
        assert_eq!(events[1]["event"], "access_request_poll_recovered");
        assert_eq!(events[1]["polls"], 2);
        events.clear();
    }

    let unavailable = MockServer::start(Arc::new(|_| MockResponse {
        status: 0,
        body: Vec::new(),
        delay_ms: 0,
    }))
    .await;
    let mut client = AccessClient::with_trust(
        unavailable.url(),
        None,
        None,
        None,
        Arc::new(Diagnostics::new(Some(sink.clone()))),
    )
    .unwrap();
    client.set_poll_timing(Duration::from_secs(5), Duration::from_millis(5));
    assert!(tokio::time::timeout(
        Duration::from_millis(100),
        client.wait_for_request(&poll_request(), false)
    )
    .await
    .is_err());
    let events = sink.0.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["event"], "access_request_poll_failed");
    assert_eq!(events[0]["level"], "warn");
}

#[test]
fn invalid_ca_is_rejected() {
    let error = AccessClient::with_trust(
        Url::parse("https://example.test").unwrap(),
        None,
        Some(b"not a certificate"),
        None,
        Arc::default(),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind, AccessErrorKind::Protocol);
}

#[test]
fn error_kinds_are_retryable_only_for_transport() {
    assert!(AccessError::transport("x").is_retryable_transport());
    assert!(!AccessError::timeout().is_retryable_transport());
    assert!(AccessError::wait_timeout("rpc").is_retryable_transport());
    assert!(!AccessError::wait_timeout("rpc").definitely_not_sent());
    assert!(!AccessError::protocol("invalid wire data").is_retryable_transport());
    assert!(!AccessError {
        kind: AccessErrorKind::Http,
        status: Some(500),
        code: None,
        message: "x".into(),
        reason: String::new(),
        meter: None,
        reset_at: None,
        retry_after_ms: None,
    }
    .is_retryable_transport());
}

#[tokio::test]
async fn https_reads_are_bounded_before_decoding() {
    use crate::access::transport::{TransportBudget, TransportProfile, TransportSettings};
    let server = MockServer::start(Arc::new(|_| MockResponse {
        status: 200,
        // Larger than the compact profile's encoded envelope plus its
        // bounded JSON overhead.
        body: vec![b' '; 13 * 1024 * 1024],
        delay_ms: 0,
    }))
    .await;
    let compact = TransportBudget::resolve(&TransportSettings {
        profile: TransportProfile::Compact,
        overrides: None,
    })
    .unwrap();
    let client = AccessClient::new(server.url(), None)
        .unwrap()
        .with_transport_budget(compact);
    let error = client.list_hosts().await.unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::PayloadTooLarge));
    assert!(!error.message.contains("hosts"));
}

#[tokio::test]
async fn additive_response_fields_are_ignored_and_unknown_enums_are_actionable() {
    // A newer peer adding a field must not break an older reader.
    let additive = MockServer::start(Arc::new(|_| MockResponse {
        status: 200,
        body: br#"{"hosts":[],"futureField":true}"#.to_vec(),
        delay_ms: 0,
    }))
    .await;
    let client = AccessClient::new(additive.url(), None).unwrap();
    assert!(client.list_hosts().await.unwrap().is_empty());

    // An enum value this reader does not know is a version mismatch, not a
    // silently parsed zero value.
    let unknown = MockServer::start(Arc::new(|_| MockResponse {
        status: 200,
        body: br#"{"requestId":"r-1","status":"FUTURE_STATUS"}"#.to_vec(),
        delay_ms: 0,
    }))
    .await;
    let client = AccessClient::new(unknown.url(), None).unwrap();
    let error = client.get_request("r-1").await.unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::ProtocolVersionIncompatible));
    assert!(error.message.contains("upgrade"), "{}", error.message);
}
