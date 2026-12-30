use super::*;
use crate::api::test_support::{MockResponse, MockServer};
use std::sync::{Arc, Mutex};
use whalerein_proto::{
    RelayObject, RelayObjectFinishRequest, RelayObjectReservation, RequestKind, RequestReceipt,
    RequestState,
};

fn service(server: &MockServer, cache: Arc<Cache>) -> CommandService {
    CommandService::new(
        Arc::new(AccessClient::new(server.url(), Some("device-token".into())).unwrap()),
        cache,
    )
}

fn request(body: Vec<u8>, kind: RequestKind) -> HostRequest {
    let digest = (!body.is_empty()).then(|| sha256(&body).to_vec());
    build_request(
        "r-1",
        "h-1",
        "d-1",
        kind,
        if kind == RequestKind::Command {
            "c-1"
        } else {
            ""
        },
        digest.unwrap_or_default(),
        now_unix_ms() + 30_000,
        "chan",
        body,
    )
}

async fn start_relay_server(
    order: Arc<Mutex<Vec<String>>>,
    state: Arc<Mutex<Option<HostRequest>>>,
) -> MockServer {
    let object_id = "f".repeat(32);
    MockServer::start(Arc::new(move |mock| {
        order
            .lock()
            .unwrap()
            .push(format!("{} {}", mock.method, mock.path));
        match (mock.method.as_str(), mock.path.as_str()) {
            ("POST", "/v1/relay/objects") => {
                let reserve: whalerein_proto::RelayObjectReserveRequest =
                    serde_json::from_slice(&mock.body).unwrap();
                if !reserve.part_intents.is_empty() {
                    // An `access-http` deployment rejects part
                    // declarations, so the client negotiates once without
                    // them before uploading through the Access path.
                    return MockResponse::json(
                        409,
                        &whalerein_proto::ErrorResponse {
                            code: ErrorCode::Conflict as i32,
                            message: "parts are not supported by this deployment".into(),
                            reason: "contract_mismatch".into(),
                            ..Default::default()
                        },
                    );
                }
                MockResponse::json(
                    200,
                    &RelayObjectReservation {
                        object_id: object_id.clone(),
                        owner_node_id: "node-1".into(),
                        upload_path: format!("/v1/relay/objects/{object_id}"),
                        max_bytes: 1024 * 1024,
                        expires_at_unix_ms: 9,
                        upload_timeout_ms: 5_000,
                        ..Default::default()
                    },
                )
            }
            ("PUT", _) => MockResponse::empty(204),
            ("POST", path) if path.ends_with("/finish") => {
                let finish: RelayObjectFinishRequest = serde_json::from_slice(&mock.body).unwrap();
                MockResponse::json(
                    200,
                    &RelayObject {
                        object_id: object_id.clone(),
                        owner_node_id: "node-1".into(),
                        purpose: PayloadPurpose::Request as i32,
                        ciphertext_bytes: finish.ciphertext_bytes,
                        sha256: finish.sha256,
                        expires_at_unix_ms: 9,
                    },
                )
            }
            ("POST", "/v1/hosts/h-1/requests") => {
                let submitted: HostRequest = serde_json::from_slice(&mock.body).unwrap();
                *state.lock().unwrap() = Some(submitted.clone());
                MockResponse::json(
                    200,
                    &RequestReceipt {
                        request_id: submitted.request_id,
                        status: whalerein_proto::OnlineStatus::HostOffline as i32,
                        command_id: submitted.command_id,
                        expires_at_unix_ms: submitted.expires_at_unix_ms,
                        error_code: 0,
                    },
                )
            }
            ("POST", path) if path.ends_with("/heartbeat") => MockResponse::empty(204),
            ("GET", path) if path.starts_with("/v1/requests/") => {
                let saved = state.lock().unwrap().clone().expect("submitted first");
                MockResponse::json(
                    200,
                    &RequestState {
                        request_id: saved.request_id,
                        host_id: saved.host_id,
                        device_id: saved.device_id,
                        status: whalerein_proto::OnlineStatus::HostOffline as i32,
                        command_id: saved.command_id,
                        ..Default::default()
                    },
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await
}

#[tokio::test]
async fn inline_body_below_and_at_the_budget_stays_inline_and_above_becomes_a_reference() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let submitted = Arc::new(Mutex::new(None));
    let server = start_relay_server(order.clone(), submitted).await;
    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    let service = service(&server, cache);
    let budget = service.transport;
    let limit = service.outbound_inline_bytes;

    let encoded_at = |len: usize| request(vec![0; len], RequestKind::Command).encoded_len() as u64;
    // The length prefix is not linear across a varint boundary, so find the
    // exact inclusive boundary with a small bounded adjustment.
    let mut at = limit
        .checked_sub(encoded_at(64) - 64)
        .expect("inline budget covers framing") as usize;
    while encoded_at(at) > limit {
        at -= 1;
    }
    while encoded_at(at + 1) <= limit {
        at += 1;
    }
    assert_eq!(encoded_at(at), limit);
    assert_eq!(encoded_at(at + 1), limit + 1);

    for (len, referenced) in [(at - 1, false), (at, false), (at + 1, true)] {
        order.lock().unwrap().clear();
        let mut request = request(vec![7; len], RequestKind::Command);
        service.ensure_representation(&mut request).await.unwrap();
        if referenced {
            let reference = request.body_reference.as_ref().expect("reference");
            assert!(request.body.is_empty());
            assert_eq!(reference.ciphertext_bytes, len as u64);
            assert_eq!(request.payload_digest, reference.sha256);
            assert_eq!(reference.purpose, PayloadPurpose::Request as i32);
            assert_eq!(reference.object_id.len(), 32);
            assert_eq!(
                order.lock().unwrap().as_slice(),
                [
                    // The first reservation probes with part intents; the
                    // HTTP deployment rejects them and the client retries
                    // the same reservation without parts.
                    "POST /v1/relay/objects".to_owned(),
                    "POST /v1/relay/objects".to_owned(),
                    format!("PUT /v1/relay/objects/{}", "f".repeat(32)),
                    format!("POST /v1/relay/objects/{}/finish", "f".repeat(32)),
                ]
            );
        } else {
            assert!(!request.body.is_empty());
            assert!(request.body_reference.is_none());
            assert!(order.lock().unwrap().is_empty());
        }
        assert_eq!(budget.packet_bytes, 512 * 1024);
    }
}

#[tokio::test]
async fn a_reference_is_finished_before_the_request_is_submitted() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let submitted = Arc::new(Mutex::new(None));
    let server = start_relay_server(order.clone(), submitted.clone()).await;
    let cache = Arc::new(Cache::open_in_memory([2; 32]).unwrap());
    let service = service(&server, cache).with_transport_budget(TransportBudget {
        packet_bytes: 4096,
        packet_overhead_bytes: 512,
        envelope_bytes: 16 * 1024 * 1024,
        ..TransportBudget::default()
    });
    let channel = SecureChannel::from_split(([3u8; 32], [4u8; 32]), "chan", "h-1", "d-1").unwrap();
    let result = service
        .control(
            "h-1",
            "d-1",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
                    whalerein_proto::SendMessage {
                        session_id: "s".into(),
                        text: "x".repeat(8 * 1024),
                        delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                        images: Vec::new(),
                        remote_refs: Vec::new(),
                        uploaded_files: Vec::new(),
                        inline_files: Vec::new(),
                    },
                )),
            },
        )
        .await;
    // The terminal copy is bodyless, so the command path reports that the
    // original identity needs recovery; the ordering facts below are what
    // this case verifies.
    assert!(result.is_err(), "{result:?}");
    let recorded = order.lock().unwrap().clone();
    let submit_at = recorded
        .iter()
        .position(|call| call.contains("/requests"))
        .expect("submitted");
    let finish_at = recorded
        .iter()
        .position(|call| call.ends_with("/finish"))
        .expect("finished");
    assert!(
        finish_at < submit_at,
        "a reference is never submitted before finish: {recorded:?}"
    );
    assert!(recorded.iter().any(|call| call.starts_with("PUT ")));
    let submitted = submitted.lock().unwrap().clone().expect("request body");
    assert!(submitted.body.is_empty());
    let reference = submitted.body_reference.expect("body reference");
    assert_eq!(submitted.payload_digest, reference.sha256);
}

#[tokio::test]
async fn a_small_body_is_submitted_inline_without_touching_the_directory() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let submitted = Arc::new(Mutex::new(None));
    let server = start_relay_server(order.clone(), submitted.clone()).await;
    let cache = Arc::new(Cache::open_in_memory([4; 32]).unwrap());
    let service = service(&server, cache);
    let channel = SecureChannel::from_split(([5u8; 32], [6u8; 32]), "chan", "h-1", "d-1").unwrap();
    let result = service
        .control(
            "h-1",
            "d-1",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
                    whalerein_proto::SendMessage {
                        session_id: "s".into(),
                        text: "small".into(),
                        delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                        images: Vec::new(),
                        remote_refs: Vec::new(),
                        uploaded_files: Vec::new(),
                        inline_files: Vec::new(),
                    },
                )),
            },
        )
        .await;
    // The terminal copy is bodyless, so the command path reports that the
    // original identity needs recovery; the ordering facts below are what
    // this case verifies.
    assert!(result.is_err(), "{result:?}");
    assert!(!order
        .lock()
        .unwrap()
        .iter()
        .any(|call| call.contains("/relay/")));
    let submitted = submitted.lock().unwrap().clone().expect("request body");
    assert!(!submitted.body.is_empty());
    assert!(submitted.body_reference.is_none());
}

#[tokio::test]
async fn wait_reserves_exactly_one_final_authoritative_lookup_on_timeout() {
    let reads = Arc::new(Mutex::new(0u32));
    let served = reads.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        if mock.method == "GET" {
            *served.lock().unwrap() += 1;
            return MockResponse::json(
                200,
                &RequestState {
                    request_id: "r-1".into(),
                    host_id: "h-1".into(),
                    device_id: "d-1".into(),
                    status: whalerein_proto::OnlineStatus::Received as i32,
                    ..Default::default()
                },
            );
        }
        MockResponse::empty(204)
    }))
    .await;
    let mut access = AccessClient::new(server.url(), None).unwrap();
    access.set_poll_timing(Duration::from_millis(150), Duration::from_millis(1));
    let cache = Arc::new(Cache::open_in_memory([6; 32]).unwrap());
    let service = CommandService::new(Arc::new(access), cache);
    let request = request(vec![1], RequestKind::Query);
    let error = service
        .wait_foreground(None, &request, false, None)
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::Timeout));
    assert_eq!(
        *reads.lock().unwrap(),
        2,
        "one reconcile read plus exactly one reserved final lookup"
    );
}

#[tokio::test]
async fn reconnect_reconciles_the_original_request_identity() {
    let reads = Arc::new(Mutex::new(0u32));
    let served = reads.clone();
    let channel_id = Arc::new(Mutex::new(String::new()));
    let observed_channel = channel_id.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        if mock.method != "GET" {
            return MockResponse::empty(204);
        }
        let mut count = served.lock().unwrap();
        *count += 1;
        let status = if *count == 1 {
            whalerein_proto::OnlineStatus::Received
        } else {
            whalerein_proto::OnlineStatus::Succeeded
        };
        MockResponse::json(
            200,
            &RequestState {
                request_id: "r-1".into(),
                host_id: "h-1".into(),
                device_id: "d-1".into(),
                status: status as i32,
                channel_id: observed_channel.lock().unwrap().clone(),
                ..Default::default()
            },
        )
    }))
    .await;
    let mut access = AccessClient::new(server.url(), None).unwrap();
    access.set_poll_timing(Duration::from_secs(5), Duration::from_millis(1));
    let cache = Arc::new(Cache::open_in_memory([7; 32]).unwrap());
    let service = CommandService::new(Arc::new(access), cache);
    let request = request(vec![1], RequestKind::Query);
    *channel_id.lock().unwrap() = "chan".into();

    let (tx, rx) = mpsc::channel(4);
    tx.send(NoticeEvent::Reconnected).await.unwrap();
    let mut notices = ForegroundNotices {
        signals: rx,
        _guard: crate::connection::test_notice_guard(),
        receiver_ready: false,
        last_seen: None,
    };
    let state = service
        .wait_foreground(Some(&mut notices), &request, false, None)
        .await
        .unwrap();
    assert_eq!(
        state.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    assert_eq!(*reads.lock().unwrap(), 2);
}

fn notice(request_id: &str, updated: i64) -> RequestStateNotice {
    RequestStateNotice {
        request_id: request_id.into(),
        host_id: "h-1".into(),
        device_id: "d-1".into(),
        status: whalerein_proto::OnlineStatus::Succeeded as i32,
        command_id: "c-1".into(),
        updated_at_unix_ms: updated,
        result_reference: None,
        relay_version: crate::access::transport::RELAY_EPOCH_V6,
    }
}

#[tokio::test]
async fn notice_routing_ignores_foreign_stale_and_duplicate_notices() {
    let (_tx, rx) = mpsc::channel(1);
    let mut notices = ForegroundNotices {
        signals: rx,
        _guard: crate::connection::test_notice_guard(),
        receiver_ready: false,
        last_seen: None,
    };
    let request = request(vec![1], RequestKind::Command);
    assert!(!notices.accept(&notice("foreign", 2), &request));
    assert!(notices.accept(&notice("r-1", 2), &request));
    assert!(!notices.accept(&notice("r-1", 2), &request), "duplicate");
    assert!(!notices.accept(&notice("r-1", 1), &request), "stale");
    assert!(notices.accept(&notice("r-1", 3), &request), "newer");
}

#[tokio::test]
async fn an_exact_heartbeat_stops_on_a_terminal_response() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = calls.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        observed
            .lock()
            .unwrap()
            .push(format!("{} {}", mock.method, mock.path));
        MockResponse::json(
            404,
            &whalerein_proto::ErrorResponse {
                code: ErrorCode::NotFound as i32,
                message: "request not found".into(),
                ..Default::default()
            },
        )
    }))
    .await;
    let access = Arc::new(AccessClient::new(server.url(), None).unwrap());
    let mut heartbeat = CommandHeartbeat::start(access, None, "r-1".into());
    tokio::time::timeout(Duration::from_secs(5), &mut heartbeat.task)
        .await
        .expect("terminal heartbeat must stop")
        .expect("heartbeat task completed");
    assert_eq!(
        *calls.lock().unwrap(),
        vec!["POST /v1/requests/r-1/heartbeat".to_owned()],
        "only the exact request is renewed and a terminal response stops it"
    );
}

#[tokio::test]
async fn dropping_the_guard_stops_renewal_without_a_detached_heartbeat() {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let observed = calls.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        observed
            .lock()
            .unwrap()
            .push(format!("{} {}", mock.method, mock.path));
        MockResponse::empty(204)
    }))
    .await;
    let access = Arc::new(AccessClient::new(server.url(), None).unwrap());
    let heartbeat = CommandHeartbeat::start(access, None, "r-1".into());
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(heartbeat);
    let settled = calls.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(calls.lock().unwrap().len(), settled);
}

#[tokio::test]
async fn shared_connection_notices_attach_by_exact_device_and_request() {
    use crate::api::test_support::FakeAccess;

    let access = FakeAccess::start().await;
    let settings = crate::access::WsSettings::parse(&access.ws_url()).unwrap();
    let connection = crate::connection::test_connection(settings, "h-1", "d-1", "token");
    connection
        .wait_ready(&crate::api::Cancellation::new())
        .await
        .unwrap();
    let cache = Arc::new(Cache::open_in_memory([8; 32]).unwrap());
    let service = CommandService::new(
        Arc::new(AccessClient::new(access.url(), None).unwrap()),
        cache,
    )
    .with_host_connection(connection);
    // A connection for another Device never accepts this invocation.
    let other = request(vec![2], RequestKind::Command);
    let mut other = other;
    other.device_id = "d-2".into();
    assert!(service.attach_notices(&other).is_none());
    let notices = service
        .attach_notices(&request(vec![1], RequestKind::Command))
        .expect("scoped waiter attached to the shared connection");
    assert!(
        notices.receiver_ready,
        "the shared connection is subscribed"
    );
    drop(notices);
}

/// Every response must be bounded. The reference carrier exists to deliver
/// content above the inline bound, but a reference may not declare more than
/// the result bound the request admitted to Access: the client refuses it
/// with `payload_too_large` before fetching, instead of sizing the directory
/// read from the peer-declared `ciphertext_bytes` and buffering the object
/// first. A Host, or anything able to publish an envelope under a valid
/// Device token, can no longer make the client buffer an arbitrary amount of
/// memory for one result or event.
#[tokio::test]
async fn a_referenced_result_above_the_admitted_bound_is_not_downloaded() {
    use whalerein_proto::Ping;

    let object_id = "e".repeat(32);
    let oversized = vec![7u8; 2 * 1024 * 1024];
    let served = Arc::new(Mutex::new(0usize));
    let submitted: Arc<Mutex<Option<HostRequest>>> = Arc::new(Mutex::new(None));
    let reference = PayloadReference {
        object_id: object_id.clone(),
        owner_node_id: "node-1".into(),
        ciphertext_bytes: oversized.len() as u64,
        sha256: sha256(&oversized).to_vec(),
        expires_at_unix_ms: 9,
        purpose: PayloadPurpose::Result as i32,
    };
    let handler_reference = reference.clone();
    let handler_body = oversized.clone();
    let handler_served = served.clone();
    let handler_submitted = submitted.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        match (mock.method.as_str(), mock.path.as_str()) {
            ("POST", "/v1/hosts/h-1/requests") => {
                let request: HostRequest = serde_json::from_slice(&mock.body).unwrap();
                let receipt = RequestReceipt {
                    request_id: request.request_id.clone(),
                    status: whalerein_proto::OnlineStatus::Received as i32,
                    command_id: request.command_id.clone(),
                    expires_at_unix_ms: request.expires_at_unix_ms,
                    error_code: 0,
                };
                *handler_submitted.lock().unwrap() = Some(request);
                MockResponse::json(200, &receipt)
            }
            ("GET", path) if path.starts_with("/v1/requests/") => {
                let request = handler_submitted
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("submitted first");
                MockResponse::json(
                    200,
                    &RequestState {
                        request_id: request.request_id.clone(),
                        host_id: request.host_id.clone(),
                        device_id: request.device_id.clone(),
                        status: whalerein_proto::OnlineStatus::Succeeded as i32,
                        command_id: request.command_id.clone(),
                        result_reference: Some(handler_reference.clone()),
                        ..Default::default()
                    },
                )
            }
            ("GET", path) if path.starts_with("/v1/relay/objects/") => {
                *handler_served.lock().unwrap() += handler_body.len();
                MockResponse {
                    status: 200,
                    body: handler_body.clone(),
                    delay_ms: 0,
                }
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let service = service(&server, Arc::new(Cache::open_in_memory([8; 32]).unwrap()))
        .with_transport_budget(TransportBudget {
            packet_bytes: 4096,
            packet_overhead_bytes: 512,
            envelope_bytes: 16 * 1024,
            reserved_bytes: 16 * 1024,
            bulk_concurrency: 1,
            transfer_timeout_ms: 2_000,
            profile: crate::access::transport::TransportProfile::Default,
        });
    let channel = SecureChannel::from_split(([9u8; 32], [10u8; 32]), "chan", "h-1", "d-1").unwrap();
    let error = service
        .query(
            "h-1",
            "d-1",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::Ping(Ping {
                    client_time_unix_ms: 1,
                })),
            },
        )
        .await
        .expect_err("a result above the admitted bound must be refused");
    let bound = submitted
        .lock()
        .unwrap()
        .clone()
        .expect("submitted request")
        .transport
        .expect("transport metadata")
        .result_max_bytes;
    assert!(
        reference.ciphertext_bytes > bound,
        "the fixture reference must exceed the admitted result bound"
    );
    let downloaded = *served.lock().unwrap() as u64;
    assert!(
        downloaded <= bound,
        "the client downloaded {downloaded} bytes for one result although it admitted at most {bound} \
         (error was {}, so the whole object was fetched before any bound applied)",
        error.code()
    );
    assert_eq!(
        error.code(),
        "payload_too_large",
        "the client must refuse a referenced result above its admitted bound"
    );
}
