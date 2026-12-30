use super::*;
use crate::api::test_support::FakeAccess;
use crate::runtime::channel::ensure_channel;
use crate::runtime::Runtime;
use crate::security::StaticIdentity;

#[tokio::test]
async fn frame_rotation_recovers_durable_command() {
    verify_channel_rotation(SecureChannel::reach_send_ceiling_for_test).await;
}

#[tokio::test]
async fn age_rotation_recovers_durable_command() {
    verify_channel_rotation(SecureChannel::reach_age_ceiling_for_test).await;
}

async fn verify_channel_rotation(reach_ceiling: fn(&SecureChannel)) {
    let access = FakeAccess::start().await;
    access.host.lock().unwrap().routing_version = crate::runtime::ROUTING_VERSION;
    let access_client =
        Arc::new(AccessClient::new(access.url(), Some("device-token".into())).unwrap());
    let runtime = Runtime::new();
    let identity = StaticIdentity::generate();
    let channel = ensure_channel(
        &runtime,
        &access_client,
        &identity,
        "host-1",
        "d-1",
        false,
        Some(&access.fingerprint()),
        Some("grant-1"),
    )
    .await
    .unwrap();
    let cache = Arc::new(Cache::open_in_memory([7u8; 32]).unwrap());
    let service = CommandService::new(access_client.clone(), cache.clone());

    let response = service
        .query(
            "host-1",
            "d-1",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::ListSessions(
                    whalerein_proto::ListSessions {
                        instance_id: None,
                        ..Default::default()
                    },
                )),
            },
        )
        .await
        .unwrap();
    match response.payload {
        Some(whalerein_proto::response_payload::Payload::SessionList(list)) => {
            assert_eq!(list.sessions[0].session_id, "session-1");
        }
        _ => panic!("unexpected response"),
    }

    let handle = service
        .control(
            "host-1",
            "d-1",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
                    whalerein_proto::SendMessage {
                        delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                        images: Vec::new(),
                        session_id: "session-1".into(),
                        text: "hello".into(),
                        remote_refs: Vec::new(),
                        uploaded_files: Vec::new(),
                        inline_files: Vec::new(),
                    },
                )),
            },
        )
        .await
        .unwrap();
    assert_eq!(handle.status, DomainStatus::HostAccepted);
    assert_eq!(handle.message_id.as_deref(), Some("message-1"));
    assert_eq!(cache.command_counts().unwrap(), (1, 0));

    let old_aad = RequestAad {
        request_id: "old-frame",
        host_id: "host-1",
        device_id: "d-1",
        kind: RequestKind::Query,
        command_id: "",
        expires_at_unix_ms: 100,
    };
    let mut old_frame = channel.seal_request(&old_aad, b"fixture").unwrap();
    reach_ceiling(&channel);
    let replacement = ensure_channel(
        &runtime,
        &access_client,
        &identity,
        "host-1",
        "d-1",
        false,
        Some(&access.fingerprint()),
        Some("grant-1"),
    )
    .await
    .unwrap();
    assert_ne!(replacement.channel_id(), channel.channel_id());
    old_frame.channel_id = replacement.channel_id().to_owned();
    assert!(replacement
        .peer_view()
        .open_request(&old_aad, &old_frame)
        .is_err());
    let result = service
        .get_command_result("host-1", "d-1", &replacement, &handle.command_id)
        .await
        .unwrap();
    assert!(result.found);
    let confirmed = service
        .handle_from_command_result(&handle.request_id, &handle.command_id, &result)
        .unwrap();
    assert_eq!(confirmed.status, DomainStatus::Succeeded);
    assert_eq!(confirmed.message_id.as_deref(), Some("message-1"));
    assert_eq!(confirmed.request_id, handle.request_id);
    assert_eq!(confirmed.command_id, handle.command_id);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    assert_eq!(cache.command_counts().unwrap(), (0, 0));
}

#[tokio::test]
async fn lost_submit_receipts_reuse_identity_and_preserve_an_uncertain_command_for_recovery() {
    use crate::api::test_support::{MockResponse, MockServer};
    use std::sync::Mutex;

    let persisted = Arc::new(Mutex::new(Vec::<HostRequest>::new()));
    let observed = persisted.clone();
    let server = MockServer::start(Arc::new(move |request| {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/hosts/h/requests");
        observed
            .lock()
            .unwrap()
            .push(serde_json::from_slice(&request.body).unwrap());
        MockResponse::empty(0)
    }))
    .await;
    let access = Arc::new(AccessClient::new(server.url(), None).unwrap());
    let channel = SecureChannel::from_split(([9u8; 32], [10u8; 32]), "chan", "h", "d").unwrap();
    let cache = Arc::new(Cache::open_in_memory([8; 32]).unwrap());
    let service = CommandService::new(access, cache.clone());
    assert!(service
        .control(
            "h",
            "d",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::Interrupt(
                    whalerein_proto::Interrupt {
                        session_id: "s".into()
                    }
                )),
            }
        )
        .await
        .is_err());
    let requests = persisted.lock().unwrap();
    assert_eq!(requests.len(), MAX_SUBMIT_ATTEMPTS as usize);
    assert!(!requests[0].command_id.is_empty());
    for request in requests.iter() {
        // The wire field is the encoded HTTPS result bound, not the raw
        // logical envelope. Access converts it back to a raw allowance.
        assert_eq!(
            request.transport.as_ref().unwrap().result_max_bytes,
            crate::access::http::https_body_limit(
                crate::access::transport::TransportBudget::default().envelope_bytes
            ) as u64
        );
        assert_eq!(request.transport.as_ref().unwrap().grant_generation, 0);
        assert!(
            request.request_id == requests[0].request_id,
            "retry changed request identity"
        );
        assert!(
            request.command_id == requests[0].command_id,
            "retry changed command identity"
        );
        assert!(
            request.payload_digest == requests[0].payload_digest,
            "retry changed digest"
        );
        assert!(
            request.body == requests[0].body,
            "retry changed encrypted body"
        );
    }
    // Access has persisted the request; absence of a receipt cannot prove it was unsent.
    assert_eq!(
        cache.command_counts().unwrap(),
        (0, 1),
        "uncertain command must remain recoverable, not disappear"
    );
}

#[tokio::test]
async fn cancellation_after_remote_receipt_keeps_routing_metadata_across_cache_reopen() {
    use crate::api::test_support::{MockResponse, MockServer};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cache.sqlite3");
    let cache = Arc::new(Cache::open(&path, [8; 32]).unwrap());
    let received = Arc::new(tokio::sync::Notify::new());
    let ready = received.clone();
    let journal = cache.clone();
    let server = MockServer::start(Arc::new(move |_request| {
        // The durable identity must exist before remote acceptance is possible.
        assert_eq!(journal.pending_commands().unwrap().len(), 1);
        ready.notify_one();
        MockResponse::empty(0)
    }))
    .await;
    let service = CommandService::new(
        Arc::new(AccessClient::new(server.url(), None).unwrap()),
        cache.clone(),
    );
    let channel = SecureChannel::from_split(([9u8; 32], [10u8; 32]), "chan", "h", "d").unwrap();
    let task = tokio::spawn(async move {
        service
            .control(
                "h",
                "d",
                &channel,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::Interrupt(
                        whalerein_proto::Interrupt {
                            session_id: "s".into(),
                        },
                    )),
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), received.notified())
        .await
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let before = cache.pending_commands().unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].host_id, "h");
    assert_eq!(before[0].device_id, "d");
    assert_eq!(before[0].status, DomainStatus::Unknown);
    drop(server);
    drop(cache);
    assert_eq!(
        Cache::open(&path, [8; 32])
            .unwrap()
            .pending_commands()
            .unwrap(),
        before
    );
}

#[tokio::test]
async fn connection_refusals_after_a_lost_receipt_do_not_erase_uncertain_intent() {
    use crate::api::test_support::{MockResponse, MockServer};
    let cache = Arc::new(Cache::open_in_memory([8; 32]).unwrap());
    let received = Arc::new(tokio::sync::Notify::new());
    let ready = received.clone();
    let server = MockServer::start(Arc::new(move |_request| {
        ready.notify_one();
        MockResponse::empty(0)
    }))
    .await;
    let service = CommandService::new(
        Arc::new(AccessClient::new(server.url(), None).unwrap()),
        cache.clone(),
    );
    let channel = SecureChannel::from_split(([9u8; 32], [10u8; 32]), "chan", "h", "d").unwrap();
    let task = tokio::spawn(async move {
        service
            .control(
                "h",
                "d",
                &channel,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::Interrupt(
                        whalerein_proto::Interrupt {
                            session_id: "s".into(),
                        },
                    )),
                },
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), received.notified())
        .await
        .unwrap();
    drop(server);
    assert!(task.await.unwrap().is_err());
    assert_eq!(cache.command_counts().unwrap(), (0, 1));
}

#[tokio::test]
async fn failed_submit_never_writes_an_unsent_command() {
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:1").unwrap(), None).unwrap());
    let channel = SecureChannel::from_split(([9u8; 32], [10u8; 32]), "chan", "h", "d").unwrap();
    let cache = Arc::new(Cache::open_in_memory([8u8; 32]).unwrap());
    let service = CommandService::new(access, cache.clone());
    let error = service
        .control(
            "h",
            "d",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::Interrupt(
                    whalerein_proto::Interrupt {
                        session_id: "s".into(),
                    },
                )),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::Unavailable(_)));
    assert_eq!(cache.command_counts().unwrap(), (0, 0));
}
#[tokio::test]
async fn oversized_question_answer_is_rejected_before_journal_or_io() {
    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    let fake = crate::api::test_support::FakeAccess::start().await;
    let access = Arc::new(AccessClient::new(fake.url().clone(), None).unwrap());
    let service = CommandService::new(access, cache.clone());
    let payload = RequestPayload {
        payload: Some(whalerein_proto::request_payload::Payload::AnswerQuestion(
            whalerein_proto::AnswerQuestion {
                session_id: "s".into(),
                batch_id: "b".into(),
                answers: vec![whalerein_proto::QuestionAnswerItem {
                    id: "q".into(),
                    custom: Some("x".repeat(crate::access::transport::MESSAGE_BYTES)),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )),
    };
    let test_channel =
        SecureChannel::from_split(([9u8; 32], [10u8; 32]), "chan", "h-1", "d-1").unwrap();
    let error = service
        .control("h-1", "d-1", &test_channel, payload)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CoreError::Api {
            code: Some(ErrorCode::PayloadTooLarge),
            ..
        }
    ));
    assert!(cache.pending_commands().unwrap().is_empty());
    assert!(fake.host.lock().unwrap().request_traces.is_empty());
    assert_eq!(fake.host.lock().unwrap().commands_seen, 0);
}
#[tokio::test]
async fn accepted_command_result_query_rejection_remains_unknown() {
    // A rejected GetCommandResult query cannot prove the accepted command
    // failed. Even though a Host-scoped authority refusal also surfaces as
    // `HostRejected`, it stays a safe UnknownResult here so the pending command
    // identity is retained and no definitive send failure is reported.
    use crate::api::test_support::{MockResponse, MockServer};

    let server = MockServer::start(Arc::new(|request| {
        if request.method == "POST" && request.path.ends_with("/heartbeat") {
            return MockResponse::empty(204);
        }
        let query: HostRequest = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(query.kind, RequestKind::Query as i32);
        MockResponse::json(
            202,
            &RequestReceipt {
                request_id: query.request_id,
                command_id: String::new(),
                status: whalerein_proto::OnlineStatus::Rejected as i32,
                expires_at_unix_ms: query.expires_at_unix_ms,
                error_code: 0,
            },
        )
    }))
    .await;
    let cache = Arc::new(Cache::open_in_memory([4; 32]).unwrap());
    cache
        .record_command_intent(
            "original-request",
            "original-command",
            "h-1",
            "d-1",
            server.url().as_str(),
            "",
        )
        .unwrap();
    let service = CommandService::new(
        Arc::new(AccessClient::new(server.url(), None).unwrap()),
        cache.clone(),
    );
    let result = service
        .await_command_result(
            "h-1",
            "d-1",
            &SecureChannel::from_split(([5u8; 32], [6u8; 32]), "chan", "h-1", "d-1").unwrap(),
            "original-request",
            "original-command",
        )
        .await;
    let error = result.expect_err("a rejected result probe must remain unknown");
    assert_eq!(error.code(), "unknown");
    let pending = cache.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id, "original-request");
    assert_eq!(pending[0].command_id, "original-command");
}

#[test]
fn command_probe_preserves_revocation_outcomes() {
    let cache = Arc::new(Cache::open_in_memory([8; 32]).unwrap());
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:9").unwrap(), None).unwrap());
    let service = CommandService::new(access, cache);

    for error in [CoreError::Revoked, CoreError::RevokedRetentionUnverified] {
        let outcome = service
            .command_probe_outcome("req", "cmd", Err(error))
            .expect("revocation is a terminal probe outcome");
        assert!(
            matches!(
                outcome,
                Err(CoreError::Revoked | CoreError::RevokedRetentionUnverified)
            ),
            "revocation must not be downgraded to UnknownResult"
        );
    }

    let outcome = service
        .command_probe_outcome(
            "req",
            "cmd",
            Err(CoreError::Conflict("probe refused".into())),
        )
        .expect("a non-revocation query failure keeps the original identity unknown");
    assert!(matches!(outcome, Err(CoreError::UnknownResult)));
}

#[test]
fn command_probe_preserves_reauth_outcomes_and_keeps_host_refusals_unknown() {
    let cache = Arc::new(Cache::open_in_memory([9; 32]).unwrap());
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:9").unwrap(), None).unwrap());
    let service = CommandService::new(access, cache);

    for (error, expected_code, expected_action) in [
        (
            CoreError::AuthenticationRequired,
            "authentication_required",
            "reauth",
        ),
        (
            CoreError::AuthorizationExpired,
            "authorization_expired",
            "reauth",
        ),
        (
            CoreError::AuthorityClosed("host_removed".into()),
            "authority_closed",
            "reauth",
        ),
    ] {
        let outcome = service.command_probe_outcome("req", "cmd", Err(error));
        let Some(Err(returned)) = outcome else {
            panic!("{expected_code} must be a terminal probe outcome, got {outcome:?}");
        };
        assert_eq!(
            returned.code(),
            expected_code,
            "{expected_code} must not be downgraded to UnknownResult"
        );
        assert_eq!(returned.action(), expected_action, "{expected_code}");
        assert!(
            !returned.device_authorization_lost(),
            "{expected_code} must not trigger channel-recovery resubmission"
        );
    }

    // A Host-scoped authority refusal cannot be distinguished from a rejected
    // result query at this boundary. Keep it as UnknownResult so an accepted
    // command that may have executed is never turned into a definitive failure.
    let outcome = service
        .command_probe_outcome("req", "cmd", Err(CoreError::HostRejected))
        .expect("a Host refusal during a result probe must stay unknown");
    assert!(
        matches!(outcome, Err(CoreError::UnknownResult)),
        "host-scope refusal during a result probe must remain UnknownResult"
    );
}

#[test]
fn await_command_result_without_notices_does_not_busy_spin_after_backoff() {
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let outcome = rt.block_on(async {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            let dead_url = format!("http://{addr}");
            let cache = Arc::new(Cache::open_in_memory([7; 32]).unwrap());
            cache
                .record_command_intent("req-spin", "cmd-spin", "h-1", "d-1", &dead_url, "")
                .unwrap();
            let service = CommandService::new(
                Arc::new(AccessClient::new(url::Url::parse(&dead_url).unwrap(), None).unwrap()),
                cache,
            );
            tokio::time::pause();
            service
                .await_command_result(
                    "h-1",
                    "d-1",
                    &SecureChannel::from_split(([5u8; 32], [6u8; 32]), "chan", "h-1", "d-1")
                        .unwrap(),
                    "req-spin",
                    "cmd-spin",
                )
                .await
        });
        let _ = done_tx.send(outcome.is_err());
    });

    let completed = done_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("await_command_result busy-spun instead of sleeping after backoff exhaustion");
    assert!(completed);
}

#[tokio::test]
async fn production_request_lane_fails_closed_without_a_live_connection() {
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:9").unwrap(), None).unwrap());
    let cache = Arc::new(Cache::open_in_memory([9u8; 32]).unwrap());
    let service = CommandService::new(access, cache)
        .with_connections(Arc::new(crate::connection::HostConnections::new()));
    let request = build_request(
        "r-1",
        "host-1",
        "d-1",
        RequestKind::Command,
        "c-1",
        vec![1; 32],
        now_unix_ms() + 60_000,
        "ch-1",
        Vec::new(),
    );
    let error = service
        .submit_on_lane(&request, Instant::now() + Duration::from_secs(1))
        .await
        .expect_err("a shared connection without a live lane must fail closed");
    assert!(
        error.is_retryable_transport(),
        "missing lane must be retryable: {error:?}"
    );
}

#[tokio::test]
async fn production_request_lane_waits_for_a_reconnecting_generation() {
    let connections = Arc::new(crate::connection::HostConnections::new());
    connections.connect(crate::connection::ConnectionInput {
        host_id: "host-1".into(),
        device_id: "d-1".into(),
        settings: crate::access::WsSettings::parse("ws://127.0.0.1:9").unwrap(),
        token: "test".into(),
        permit_refresh: None,
        permit_expires_at: None,
        route_refresh: None,
        hub_lost: None,
        cloud_session: None,
        runtime: Arc::new(Runtime::new()),
        diagnostics: Arc::new(crate::diagnostics::journal::Diagnostics::default()),
        queue_bytes: 64 * 1024,
    });
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:9").unwrap(), None).unwrap());
    let cache = Arc::new(Cache::open_in_memory([9u8; 32]).unwrap());
    let service = CommandService::new(access, cache).with_connections(connections);
    let request = build_request(
        "r-1",
        "host-1",
        "d-1",
        RequestKind::Command,
        "c-1",
        vec![1; 32],
        now_unix_ms() + 60_000,
        "ch-1",
        Vec::new(),
    );
    let started = Instant::now();
    let error = service
        .submit_on_lane(&request, Instant::now() + Duration::from_millis(300))
        .await
        .expect_err("a reconnect window that never subscribes must time out");
    assert_eq!(error.kind, crate::access::AccessErrorKind::WaitTimeout);
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "lane acquisition must wait for the next generation instead of failing fast"
    );
}

#[tokio::test]
async fn a_safe_read_retries_on_the_generation_after_a_missed_reply_budget() {
    let server = crate::api::test_support::ScriptedWsServer::start().await;
    server.ignore_queries(1);
    let settings = crate::access::WsSettings::parse(&server.url()).expect("settings");
    let connection = crate::connection::test_connection(settings, "host-1", "device-1", "token");
    connection
        .wait_ready(&crate::api::Cancellation::new())
        .await
        .expect("ready");
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:9").unwrap(), None).unwrap());
    let cache = Arc::new(Cache::open_in_memory([7u8; 32]).unwrap());
    let service = CommandService::new(access, cache);
    let request = HostRequest {
        request_id: "read-1".into(),
        host_id: "host-1".into(),
        device_id: "device-1".into(),
        channel_id: "chan-1".into(),
        expires_at_unix_ms: now_unix_ms() + 30_000,
        relay_version: crate::access::transport::RELAY_EPOCH_V6,
        kind: RequestKind::Query as i32,
        ..Default::default()
    };
    let started = Instant::now();
    let result = service
        .query_lane(
            &connection,
            &request,
            true,
            QueryPolicy::Read {
                attempt_budget: Duration::from_millis(100),
            },
        )
        .await
        .expect("the safe read recovers on the replacement generation");
    assert_eq!(result.request_id, "read-1");
    assert!(started.elapsed() < Duration::from_secs(5));

    let deadline = Instant::now() + Duration::from_secs(5);
    while server.connections() < 2 {
        assert!(Instant::now() < deadline, "the connection did not recycle");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server.seen_queries(), 2);
}

#[test]
fn command_probe_preserves_protocol_mismatches() {
    let cache = Arc::new(Cache::open_in_memory([10; 32]).unwrap());
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:9").unwrap(), None).unwrap());
    let service = CommandService::new(access, cache);

    // A protocol mismatch from the result query is a terminal upgrade outcome
    // for this command identity, not an unconfirmed unknown result.
    let outcome = service
        .command_probe_outcome("req", "cmd", Err(CoreError::ProtocolIncompatible))
        .expect("a protocol mismatch is a terminal probe outcome");
    assert!(
        matches!(outcome, Err(CoreError::ProtocolIncompatible)),
        "a protocol mismatch must not be downgraded to UnknownResult"
    );
}
