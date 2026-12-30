use super::*;
use crate::security::SecureChannel;
use whalerein_proto::OnlineStatus;

fn channel() -> SecureChannel {
    SecureChannel::from_split(([5u8; 32], [6u8; 32]), "chan", "h-1", "d-1").unwrap()
}

fn response(payload: whalerein_proto::response_payload::Payload) -> ResponsePayload {
    ResponsePayload {
        payload: Some(payload),
        error_code: 0,
        error_detail: String::new(),
    }
}

fn state_with(
    channel: &SecureChannel,
    request: &HostRequest,
    payload: ResponsePayload,
    status: DomainStatus,
    request_id: &str,
    expires_at: i64,
    command_id: &str,
) -> RequestState {
    let aad = RequestAad {
        request_id,
        host_id: "h-1",
        device_id: "d-1",
        kind: RequestKind::try_from(request.kind).unwrap(),
        command_id,
        expires_at_unix_ms: expires_at,
    };
    let frame = channel
        .peer_view()
        .seal_request(&aad, &payload.encode_to_vec())
        .unwrap();
    RequestState {
        request_id: request_id.into(),
        host_id: "h-1".into(),
        device_id: "d-1".into(),
        status: match status {
            DomainStatus::Succeeded => OnlineStatus::Succeeded as i32,
            DomainStatus::HostAccepted => OnlineStatus::HostAccepted as i32,
            DomainStatus::Failed => OnlineStatus::Failed as i32,
            DomainStatus::Rejected => OnlineStatus::Rejected as i32,
            DomainStatus::HostOffline => OnlineStatus::HostOffline as i32,
            DomainStatus::Unknown => OnlineStatus::Unknown as i32,
            DomainStatus::Received => OnlineStatus::Received as i32,
        },
        command_id: command_id.into(),
        payload_digest: request.payload_digest.clone(),
        result_body: encode_frame(&frame),
        error_code: 0,
        error_message: String::new(),
        expires_at_unix_ms: expires_at,
        updated_at_unix_ms: 0,
        channel_id: channel.channel_id().into(),
        result_reference: None,
    }
}

#[test]
fn foreground_notices_accepts_distinct_status_transitions_within_same_millisecond() {
    let request = HostRequest {
        request_id: "req-1".into(),
        host_id: "h-1".into(),
        device_id: "d-1".into(),
        command_id: "cmd-1".into(),
        ..Default::default()
    };
    let (_tx, signals) = tokio::sync::mpsc::channel(4);
    let mut notices = ForegroundNotices {
        signals,
        _guard: crate::connection::test_notice_guard(),
        receiver_ready: true,
        last_seen: None,
    };
    let accepted = RequestStateNotice {
        request_id: "req-1".into(),
        host_id: "h-1".into(),
        device_id: "d-1".into(),
        command_id: "cmd-1".into(),
        status: OnlineStatus::HostAccepted as i32,
        updated_at_unix_ms: 1_000,
        ..Default::default()
    };
    let succeeded = RequestStateNotice {
        status: OnlineStatus::Succeeded as i32,
        ..accepted.clone()
    };
    assert!(notices.accept(&accepted, &request));
    assert!(
        !notices.accept(&accepted, &request),
        "exact duplicate notice must still be suppressed"
    );
    assert!(
        notices.accept(&succeeded, &request),
        "distinct status transition in the same millisecond must be accepted"
    );
}

#[test]
fn encrypted_send_envelope_fits_its_actual_wire_budget_at_the_boundary() {
    use crate::access::transport::MESSAGE_BYTES;
    use whalerein_proto::{request_payload::Payload, DeliveryMode, SendMessage};

    let channel = channel();
    let aad = RequestAad {
        request_id: "r",
        host_id: "h-1",
        device_id: "d-1",
        kind: RequestKind::Command,
        command_id: "c",
        expires_at_unix_ms: 5,
    };
    let encoded_size = |text_len| {
        let payload = RequestPayload {
            payload: Some(Payload::SendMessage(SendMessage {
                session_id: "s".into(),
                text: "x".repeat(text_len),
                delivery_mode: DeliveryMode::EnqueueAfterRun as i32,
                images: Vec::new(),
                remote_refs: Vec::new(),
                uploaded_files: Vec::new(),
                inline_files: Vec::new(),
            })),
        };
        let frame = channel
            .seal_request(&aad, &payload.encode_to_vec())
            .unwrap();
        let body = encode_frame(&frame);
        let request = build_request(
            "r",
            "h-1",
            "d-1",
            RequestKind::Command,
            "c",
            sha256(&body).to_vec(),
            5,
            channel.channel_id(),
            body,
        );
        request.encoded_len()
    };
    let sample = MESSAGE_BYTES - 4096;
    let overhead = encoded_size(sample) - sample;
    let text_at_limit = MESSAGE_BYTES - overhead;
    assert_eq!(encoded_size(text_at_limit - 1), MESSAGE_BYTES - 1);
    assert_eq!(encoded_size(text_at_limit), MESSAGE_BYTES);
    assert_eq!(encoded_size(text_at_limit + 1), MESSAGE_BYTES + 1);
}

#[test]
fn lifecycle_receipts_preserve_identity_and_reject_ambiguous_data() {
    use whalerein_proto::{LifecycleDisposition, LifecycleReceipt as WireReceipt};
    let make = |session_id: &str, operation: &str, disposition: i32, warning_code: &str| {
        response(
            whalerein_proto::response_payload::Payload::LifecycleReceipt(WireReceipt {
                parent_session_id: String::new(),
                session_id: session_id.into(),
                operation: operation.into(),
                disposition,
                warning_code: warning_code.into(),
                operation_id: String::new(),
                phase: String::new(),
                reason_code: String::new(),
                retryable: false,
                reconcile_mode: String::new(),
                reconcile_key: String::new(),
                warning_detail: None,
                session: None,
            }),
        )
    };
    let ready = make("session", "create", LifecycleDisposition::Ready as i32, "");
    assert_eq!(
        lifecycle_receipt_of(&ready).unwrap().unwrap().session_id,
        "session"
    );
    let warning = make(
        "session",
        "create",
        LifecycleDisposition::ReadyWithWarning as i32,
        "workspace_attach_failed",
    );
    assert_eq!(
        lifecycle_receipt_of(&warning).unwrap().unwrap().disposition,
        "READY_WITH_WARNING"
    );
    for bad in [
        make("", "create", 1, ""),
        make("session", "fork", 1, ""),
        make("session", "create", 2, "private"),
        make("session", "create", 0, ""),
    ] {
        assert!(matches!(
            lifecycle_receipt_of(&bad),
            Err(CoreError::UnknownResult)
        ));
    }
    assert!(
        lifecycle_receipt_of(&response(whalerein_proto::response_payload::Payload::Pong(
            Default::default()
        )))
        .unwrap()
        .is_none()
    );
}

#[test]
fn fork_receipt_requires_distinct_parent_and_child() {
    use whalerein_proto::{LifecycleDisposition, LifecycleReceipt as WireReceipt};
    let receipt = |parent: &str, child: &str| {
        response(
            whalerein_proto::response_payload::Payload::LifecycleReceipt(WireReceipt {
                session_id: child.into(),
                parent_session_id: parent.into(),
                operation: "fork".into(),
                disposition: LifecycleDisposition::Ready as i32,
                warning_code: String::new(),
                operation_id: String::new(),
                phase: String::new(),
                reason_code: String::new(),
                retryable: false,
                reconcile_mode: String::new(),
                reconcile_key: String::new(),
                warning_detail: None,
                session: None,
            }),
        )
    };
    let valid = lifecycle_receipt_of(&receipt("parent", "child"))
        .unwrap()
        .unwrap();
    assert_eq!(valid.parent_session_id.as_deref(), Some("parent"));
    assert!(matches!(
        lifecycle_receipt_of(&receipt("", "child")),
        Err(CoreError::UnknownResult)
    ));
    assert!(matches!(
        lifecycle_receipt_of(&receipt("same", "same")),
        Err(CoreError::UnknownResult)
    ));
}

#[test]
fn session_create_uses_complete_encrypted_forwarded_envelope_budget() {
    use whalerein_proto::{request_payload::Payload, CreateSession};
    let channel = channel();
    let aad = RequestAad {
        request_id: "r",
        host_id: "h-1",
        device_id: "d-1",
        kind: RequestKind::Command,
        command_id: "c",
        expires_at_unix_ms: 5,
    };
    let request_for = |length| {
        let payload = RequestPayload {
            payload: Some(Payload::CreateSession(CreateSession {
                workspace_id: Some("x".repeat(length)),
                ..Default::default()
            })),
        };
        let frame = channel
            .seal_request(&aad, &payload.encode_to_vec())
            .unwrap();
        let body = encode_frame(&frame);
        build_request(
            "r",
            "h-1",
            "d-1",
            RequestKind::Command,
            "c",
            sha256(&body).to_vec(),
            5,
            channel.channel_id(),
            body,
        )
    };
    let target = crate::access::transport::MESSAGE_BYTES;
    let sample = target - 4096;
    let probe = request_for(sample);
    let at = target - (probe.encoded_len() - sample);
    for delta in [-1isize, 0, 1] {
        let request = request_for(at.checked_add_signed(delta).unwrap());
        assert_eq!(
            request.encoded_len(),
            target.checked_add_signed(delta).unwrap()
        );
        assert_eq!(ensure_forwardable(&request).is_ok(), delta <= 0);
    }
}

#[tokio::test]
async fn oversized_session_create_is_rejected_before_journal_or_io() {
    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    let fake = crate::api::test_support::FakeAccess::start().await;
    let access = Arc::new(AccessClient::new(fake.url().clone(), None).unwrap());
    let service = CommandService::new(access, cache.clone());
    let payload = RequestPayload {
        payload: Some(whalerein_proto::request_payload::Payload::CreateSession(
            whalerein_proto::CreateSession {
                workspace_id: Some("x".repeat(crate::access::transport::MESSAGE_BYTES)),
                ..Default::default()
            },
        )),
    };
    let error = service
        .control("h-1", "d-1", &channel(), payload)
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

#[test]
fn build_request_sets_protocol_and_channel() {
    let request = build_request(
        "r",
        "h",
        "d",
        RequestKind::Command,
        "c",
        vec![1, 2],
        5,
        "chan",
        vec![3],
    );
    assert_eq!(request.protocol_version, PROTOCOL_VERSION);
    assert_eq!(request.channel_id, "chan");
    assert_eq!(request.command_id, "c");
    assert_eq!(request.kind, RequestKind::Command as i32);
}

#[test]
fn decrypts_response_and_surfaces_domain_errors() {
    let channel = channel();
    let request = build_request(
        "r",
        "h-1",
        "d-1",
        RequestKind::Query,
        "",
        vec![],
        10,
        channel.channel_id(),
        vec![],
    );
    let state = state_with(
        &channel,
        &request,
        response(whalerein_proto::response_payload::Payload::Pong(
            Default::default(),
        )),
        DomainStatus::Succeeded,
        "r",
        10,
        "",
    );
    let aad = RequestAad {
        request_id: "r",
        host_id: "h-1",
        device_id: "d-1",
        kind: RequestKind::Query,
        command_id: "",
        expires_at_unix_ms: 10,
    };
    assert!(decrypt_response(&channel, &aad, &state).is_ok());

    let mut error_payload = ResponsePayload {
        payload: None,
        error_code: ErrorCode::PayloadDigestMismatch as i32,
        error_detail: "bad digest".into(),
    };
    error_payload.error_detail.push('\n');
    let state = state_with(
        &channel,
        &request,
        error_payload,
        DomainStatus::Failed,
        "r",
        10,
        "",
    );
    assert!(matches!(
        decrypt_response(&channel, &aad, &state),
        Err(CoreError::Host {
            code: Some(ErrorCode::PayloadDigestMismatch),
            ..
        })
    ));
}

#[test]
fn old_channel_is_reported_as_channel_mismatch() {
    let channel = channel();
    let new = SecureChannel::from_split(([6u8; 32], [7u8; 32]), "chan-2", "h-1", "d-1").unwrap();
    let request = build_request(
        "r",
        "h-1",
        "d-1",
        RequestKind::Query,
        "",
        vec![],
        10,
        channel.channel_id(),
        vec![],
    );
    let state = state_with(
        &channel,
        &request,
        response(whalerein_proto::response_payload::Payload::Pong(
            Default::default(),
        )),
        DomainStatus::Succeeded,
        "r",
        10,
        "",
    );
    let aad = RequestAad {
        request_id: "r",
        host_id: "h-1",
        device_id: "d-1",
        kind: RequestKind::Query,
        command_id: "",
        expires_at_unix_ms: 10,
    };
    assert!(matches!(
        decrypt_response(&new, &aad, &state),
        Err(CoreError::ChannelMismatch)
    ));
}

#[test]
fn maps_each_request_status_to_its_stable_error() {
    assert!(matches!(
        status_error(DomainStatus::HostOffline, None),
        CoreError::HostOffline
    ));
    assert!(matches!(
        status_error(DomainStatus::Rejected, None),
        CoreError::HostRejected
    ));
    assert!(matches!(
        status_error(DomainStatus::Unknown, None),
        CoreError::UnknownResult
    ));
    assert_eq!(
        status_error(DomainStatus::Failed, Some(ErrorCode::ApprovalExpired)).exit_code(),
        8
    );
    assert!(matches!(
        status_error(DomainStatus::Received, None),
        CoreError::Internal(_)
    ));
}

#[test]
fn response_error_sanitizes_message() {
    let payload = ResponsePayload {
        payload: None,
        error_code: ErrorCode::Conflict as i32,
        error_detail: "a\nb".into(),
    };
    let error = response_error(&payload);
    assert_eq!(error.exit_code(), 8);
    assert!(!error.to_string().contains('\n'));
}

async fn control_with_result_fixture(
    mode: &'static str,
) -> (CoreResult<CommandHandle>, Arc<Cache>) {
    use crate::api::test_support::{MockResponse, MockServer};
    use std::sync::Mutex;
    let state = Arc::new(Mutex::new(None::<HostRequest>));
    let saved = state.clone();
    let channel = channel();
    let remote = channel.clone();
    let server = MockServer::start(Arc::new(move |mock| {
        if mock.method == "POST" && mock.path.ends_with("/heartbeat") {
            return MockResponse::empty(204);
        }
        if mock.method == "POST" {
            let request: HostRequest = serde_json::from_slice(&mock.body).unwrap();
            let receipt = RequestReceipt {
                request_id: if mode == "wrong-receipt-request" {
                    "wrong-request".into()
                } else {
                    request.request_id.clone()
                },
                command_id: if mode == "wrong-receipt-command" {
                    "wrong-command".into()
                } else {
                    request.command_id.clone()
                },
                status: match mode {
                    "lost-result" => OnlineStatus::Succeeded as i32,
                    "rejected-receipt"
                    | "wrong-receipt-request"
                    | "wrong-receipt-command"
                    | "receipt-negative-state-success" => OnlineStatus::Rejected as i32,
                    "unknown-receipt" => OnlineStatus::Unknown as i32,
                    "offline-receipt" => OnlineStatus::HostOffline as i32,
                    _ => OnlineStatus::Received as i32,
                },
                expires_at_unix_ms: request.expires_at_unix_ms,
                error_code: 0,
            };
            *saved.lock().unwrap() = Some(request);
            if mode == "conflict-wrong-state-host" {
                return MockResponse::empty(409);
            }
            return MockResponse::json(200, &receipt);
        }
        if mode == "lost-result" {
            return MockResponse::empty(503);
        }
        let request = saved.lock().unwrap().clone().unwrap();
        let payload = if matches!(mode, "domain-error" | "failed-domain") {
            ResponsePayload {
                error_code: ErrorCode::Conflict as i32,
                ..Default::default()
            }
        } else {
            response(whalerein_proto::response_payload::Payload::CommandAccepted(
                CommandAccepted {
                    message_id: "fixture-message".into(),
                    ..Default::default()
                },
            ))
        };
        let status = match mode {
            "accepted-empty" => DomainStatus::HostAccepted,
            "rejected-receipt" => DomainStatus::Rejected,
            "offline-receipt" => DomainStatus::HostOffline,
            "failed-domain"
            | "failed-empty"
            | "failed-frame"
            | "state-negative-authenticated-success"
            | "wrong-state-request"
            | "wrong-state-host"
            | "wrong-state-device"
            | "wrong-state-command" => DomainStatus::Failed,
            _ => DomainStatus::Succeeded,
        };
        let mut result = state_with(
            &remote,
            &request,
            payload,
            status,
            &request.request_id,
            request.expires_at_unix_ms,
            &request.command_id,
        );
        match mode {
            "wrong-state-request" => {
                result.request_id = "wrong-request".into();
                result.result_body.clear();
            }
            "wrong-state-host" | "conflict-wrong-state-host" => {
                result.host_id = "wrong-host".into();
                result.result_body.clear();
            }
            "wrong-state-device" => {
                result.device_id = "wrong-device".into();
                result.result_body.clear();
            }
            "wrong-state-command" => {
                result.command_id = "wrong-command".into();
                result.result_body.clear();
            }
            "accepted-empty" | "succeeded-empty" | "rejected-receipt" | "offline-receipt" => {
                result.result_body.clear()
            }
            "failed-empty" => {
                result.result_body.clear();
                result.error_code = ErrorCode::Conflict as i32;
            }
            "malformed-frame" | "failed-frame" => result.result_body = vec![255],
            "old-channel" => {
                let mut frame = decode_frame(&result.result_body).unwrap();
                frame.channel_id = "another-channel".into();
                result.result_body = encode_frame(&frame);
            }
            "tampered-frame" => {
                let mut frame = decode_frame(&result.result_body).unwrap();
                frame.ciphertext[0] ^= 1;
                result.result_body = encode_frame(&frame);
            }
            "malformed-payload" => {
                let aad = RequestAad {
                    request_id: &request.request_id,
                    host_id: &request.host_id,
                    device_id: &request.device_id,
                    kind: RequestKind::Command,
                    command_id: &request.command_id,
                    expires_at_unix_ms: request.expires_at_unix_ms,
                };
                result.result_body =
                    encode_frame(&remote.peer_view().seal_request(&aad, &[255]).unwrap());
            }
            _ => {}
        }
        MockResponse::json(200, &result)
    }))
    .await;
    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    let service = CommandService::new(
        Arc::new(AccessClient::new(server.url(), None).unwrap()),
        cache.clone(),
    );
    let result = service
        .control(
            "h-1",
            "d-1",
            &channel,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::Interrupt(
                    whalerein_proto::Interrupt {
                        session_id: "s".into(),
                    },
                )),
            },
        )
        .await;
    (result, cache)
}

#[tokio::test]
async fn nonempty_corrupt_query_failure_cannot_be_masked_by_cleartext_status() {
    use crate::api::test_support::{MockResponse, MockServer};
    use std::sync::Mutex;
    for nonempty in [true, false] {
        let saved = Arc::new(Mutex::new(None::<HostRequest>));
        let shared = saved.clone();
        let channel = channel();
        let remote = channel.clone();
        let server = MockServer::start(Arc::new(move |mock| {
            if mock.method == "POST" {
                let request: HostRequest = serde_json::from_slice(&mock.body).unwrap();
                let receipt = RequestReceipt {
                    request_id: request.request_id.clone(),
                    command_id: request.command_id.clone(),
                    status: OnlineStatus::Received as i32,
                    expires_at_unix_ms: request.expires_at_unix_ms,
                    error_code: 0,
                };
                *shared.lock().unwrap() = Some(request);
                return MockResponse::json(200, &receipt);
            }
            let request = shared.lock().unwrap().clone().unwrap();
            let mut result = state_with(
                &remote,
                &request,
                response(whalerein_proto::response_payload::Payload::Pong(
                    Default::default(),
                )),
                DomainStatus::Failed,
                &request.request_id,
                request.expires_at_unix_ms,
                &request.command_id,
            );
            result.result_body = if nonempty { vec![255] } else { vec![] };
            result.error_code = ErrorCode::Unavailable as i32;
            MockResponse::json(200, &result)
        }))
        .await;
        let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
        let service = CommandService::new(
            Arc::new(AccessClient::new(server.url(), None).unwrap()),
            cache,
        );
        let payload = RequestPayload {
            payload: Some(whalerein_proto::request_payload::Payload::GetSession(
                whalerein_proto::GetSession {
                    session_id: "fixture".into(),
                },
            )),
        };
        let result = service.query("h-1", "d-1", &channel, payload).await;
        if nonempty {
            assert!(matches!(result, Err(CoreError::Security(_))));
        } else {
            assert!(matches!(
                result,
                Err(CoreError::Host {
                    code: Some(ErrorCode::Unavailable),
                    ..
                })
            ));
        }
    }
}

#[tokio::test]
async fn an_authenticated_initial_success_settles_with_the_exact_message_identity() {
    let (result, cache) = control_with_result_fixture("valid-success").await;
    let handle = result.unwrap();
    assert_eq!(handle.status, DomainStatus::Succeeded);
    assert_eq!(handle.message_id.as_deref(), Some("fixture-message"));
    assert!(cache.pending_commands().unwrap().is_empty());
    assert_eq!(
        cache.get_command(&handle.request_id).unwrap().unwrap().1,
        "succeeded"
    );
}

#[tokio::test]
async fn authenticated_failures_settle_but_unproven_or_invalid_results_remain_pending() {
    for mode in ["failed-domain", "failed-empty", "failed-frame"] {
        let (result, cache) = control_with_result_fixture(mode).await;
        match mode {
            "failed-domain" => {
                assert!(matches!(
                    result,
                    Err(CoreError::Host {
                        code: Some(ErrorCode::Conflict),
                        ..
                    })
                ));
                assert!(cache.pending_commands().unwrap().is_empty());
            }
            "failed-empty" => {
                assert!(matches!(result, Err(CoreError::StaleCommand { .. })));
                assert_eq!(cache.pending_commands().unwrap().len(), 1);
            }
            _ => {
                assert!(matches!(result, Err(CoreError::Security(_))));
                assert_eq!(cache.pending_commands().unwrap().len(), 1);
            }
        }
    }
}

#[tokio::test]
async fn initial_control_rejects_mismatched_receipt_and_state_identity_without_settlement() {
    for mode in [
        "wrong-receipt-request",
        "wrong-receipt-command",
        "wrong-state-request",
        "wrong-state-host",
        "wrong-state-device",
        "wrong-state-command",
        "conflict-wrong-state-host",
    ] {
        let (result, cache) = control_with_result_fixture(mode).await;
        assert!(matches!(result, Err(CoreError::Security(_))), "{mode}");
        assert_eq!(cache.pending_commands().unwrap().len(), 1, "{mode}");
    }
}

#[tokio::test]
async fn authenticated_success_is_not_discarded_by_negative_receipt_status() {
    let (result, cache) = control_with_result_fixture("receipt-negative-state-success").await;
    let handle = result.unwrap();
    assert_eq!(handle.status, DomainStatus::Succeeded);
    assert_eq!(handle.message_id.as_deref(), Some("fixture-message"));
    assert!(cache.pending_commands().unwrap().is_empty());
}

#[tokio::test]
async fn authenticated_success_with_negative_status_requires_host_recovery() {
    let (result, cache) = control_with_result_fixture("state-negative-authenticated-success").await;
    assert!(matches!(result, Err(CoreError::StaleCommand { .. })));
    assert_eq!(cache.pending_commands().unwrap().len(), 1);
}

#[tokio::test]
async fn unauthenticated_negative_terminal_result_preserves_recovery_intent() {
    let (result, cache) = control_with_result_fixture("failed-frame").await;
    assert!(matches!(result, Err(CoreError::Security(_))));
    assert_eq!(cache.pending_commands().unwrap().len(), 1);
}

#[tokio::test]
async fn an_old_channel_control_result_preserves_recovery_identifiers() {
    let (result, cache) = control_with_result_fixture("old-channel").await;
    let pending = cache.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    match result {
        Err(CoreError::StaleCommand {
            request_id,
            command_id,
        }) => {
            assert_eq!(request_id, pending[0].request_id);
            assert_eq!(command_id, pending[0].command_id);
        }
        _ => panic!("old channel must require result recovery"),
    }
}

#[tokio::test]
async fn unverified_negative_receipts_preserve_intent_and_require_recovery() {
    for mode in ["rejected-receipt", "offline-receipt", "unknown-receipt"] {
        let (result, cache) = control_with_result_fixture(mode).await;
        if mode == "unknown-receipt" {
            assert!(matches!(result, Err(CoreError::UnknownResult)));
        } else {
            assert!(matches!(result, Err(CoreError::StaleCommand { .. })));
        }
        assert_eq!(cache.pending_commands().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn terminal_success_receipt_does_not_settle_before_its_result_is_available() {
    let (result, cache) = control_with_result_fixture("lost-result").await;
    assert!(result.is_err());
    assert_eq!(cache.pending_commands().unwrap().len(), 1);
}

#[tokio::test]
async fn malformed_tampered_or_domain_error_success_results_cannot_report_success_or_erase_intent()
{
    for mode in [
        "malformed-frame",
        "tampered-frame",
        "malformed-payload",
        "domain-error",
        "succeeded-empty",
    ] {
        let (result, cache) = control_with_result_fixture(mode).await;
        assert!(result.is_err(), "an invalid success response must fail");
        assert_eq!(cache.pending_commands().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn host_acceptance_without_a_terminal_payload_remains_a_recoverable_handle() {
    let (result, cache) = control_with_result_fixture("accepted-empty").await;
    let handle = result.unwrap();
    assert_eq!(handle.status, DomainStatus::HostAccepted);
    assert!(handle.message_id.is_none());
    assert_eq!(cache.pending_commands().unwrap().len(), 1);
}

#[test]
fn an_invalid_recovered_success_payload_keeps_the_command_available_for_recovery() {
    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    cache
        .record_command_intent("r", "c", "h", "d", "http://127.0.0.1:1/", "")
        .unwrap();
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:1").unwrap(), None).unwrap());
    let service = CommandService::new(access, cache.clone());
    let before = cache.pending_commands().unwrap();
    let result = CommandResult {
        found: true,
        status: OnlineStatus::Succeeded as i32,
        error_code: 0,
        result_payload: vec![255],
    };
    assert!(service
        .handle_from_command_result("r", "c", &result)
        .is_err());
    assert_eq!(cache.pending_commands().unwrap(), before);
}

#[test]
fn unknown_status_with_an_unknown_lifecycle_receipt_is_recoverable() {
    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:1").unwrap(), None).unwrap());
    let service = CommandService::new(access, cache);
    let payload = ResponsePayload {
        payload: Some(
            whalerein_proto::response_payload::Payload::LifecycleReceipt(
                whalerein_proto::LifecycleReceipt {
                    session_id: String::new(),
                    parent_session_id: String::new(),
                    operation: "create".into(),
                    disposition: whalerein_proto::LifecycleDisposition::Unknown as i32,
                    warning_code: String::new(),
                    operation_id: "operation-1".into(),
                    phase: "NATIVE".into(),
                    reason_code: "NATIVE_OUTCOME_UNKNOWN".into(),
                    retryable: false,
                    reconcile_mode: "OPERATION_ID".into(),
                    reconcile_key: "operation-1".into(),
                    warning_detail: None,
                    session: None,
                },
            ),
        ),
        ..Default::default()
    };
    let result = CommandResult {
        found: true,
        status: OnlineStatus::Unknown as i32,
        error_code: 0,
        result_payload: payload.encode_to_vec(),
    };
    let handle = service
        .handle_from_command_result("r", "c", &result)
        .unwrap();
    assert_eq!(handle.status, DomainStatus::Unknown);
    let receipt = handle.lifecycle_receipt.unwrap();
    assert_eq!(receipt.disposition, "UNKNOWN");
    assert_eq!(receipt.operation_id.as_deref(), Some("operation-1"));
}

#[test]
fn lifecycle_recovery_validates_kind_after_reopening_the_command_journal() {
    for (kind, wrong_kind) in [("create", "fork"), ("fork", "create")] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.sqlite");
        let cache = Cache::open(&path, [1; 32]).unwrap();
        cache
            .record_typed_command_intent(CommandIntent {
                request_id: "r",
                command_id: "c",
                host_id: "h",
                device_id: "d",
                access_url: "http://127.0.0.1:1/",
                host_fingerprint: "fingerprint",
                command_kind: kind,
                command_parent_session_id: if kind == "fork" { "parent" } else { "" },
            })
            .unwrap();
        drop(cache);
        let cache = Arc::new(Cache::open(&path, [1; 32]).unwrap());
        let access = Arc::new(
            AccessClient::new(url::Url::parse("http://127.0.0.1:1").unwrap(), None).unwrap(),
        );
        let service = CommandService::new(access, cache.clone());
        let mut result = CommandResult {
            found: true,
            status: OnlineStatus::Succeeded as i32,
            // A valid but non-lifecycle variant: the recovered result
            // cannot prove the recorded command kind.
            result_payload: response(whalerein_proto::response_payload::Payload::Pong(
                Default::default(),
            ))
            .encode_to_vec(),
            error_code: 0,
        };
        assert!(matches!(
            service.handle_from_command_result("r", "c", &result),
            Err(CoreError::UnknownResult)
        ));
        let encode = |operation: &str| {
            ResponsePayload {
                payload: Some(
                    whalerein_proto::response_payload::Payload::LifecycleReceipt(
                        whalerein_proto::LifecycleReceipt {
                            session_id: "child".into(),
                            parent_session_id: if operation == "fork" {
                                "parent".into()
                            } else {
                                String::new()
                            },
                            operation: operation.into(),
                            disposition: whalerein_proto::LifecycleDisposition::Ready as i32,
                            warning_code: String::new(),
                            operation_id: String::new(),
                            phase: String::new(),
                            reason_code: String::new(),
                            retryable: false,
                            reconcile_mode: String::new(),
                            reconcile_key: String::new(),
                            warning_detail: None,
                            session: None,
                        },
                    ),
                ),
                ..Default::default()
            }
            .encode_to_vec()
        };
        result.result_payload = encode(wrong_kind);
        assert!(matches!(
            service.handle_from_command_result("r", "c", &result),
            Err(CoreError::UnknownResult)
        ));
        assert_eq!(cache.pending_commands().unwrap().len(), 1);
        if kind == "fork" {
            let mut wrong_parent = ResponsePayload::decode(encode("fork").as_slice()).unwrap();
            if let Some(whalerein_proto::response_payload::Payload::LifecycleReceipt(
                ref mut receipt,
            )) = wrong_parent.payload
            {
                receipt.parent_session_id = "different-parent".into();
            }
            result.result_payload = wrong_parent.encode_to_vec();
            assert!(matches!(
                service.handle_from_command_result("r", "c", &result),
                Err(CoreError::UnknownResult)
            ));
            assert_eq!(cache.pending_commands().unwrap().len(), 1);
        }
        result.result_payload = encode(kind);
        let handle = service
            .handle_from_command_result("r", "c", &result)
            .unwrap();
        assert_eq!(handle.lifecycle_receipt.unwrap().operation, kind);
        assert!(cache.pending_commands().unwrap().is_empty());
    }
}

#[test]
fn recovered_definitive_failure_settles_the_intent_before_returning_its_domain_error() {
    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    cache
        .record_command_intent("r", "c", "h", "d", "http://127.0.0.1:1/", "")
        .unwrap();
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:1").unwrap(), None).unwrap());
    let service = CommandService::new(access, cache.clone());
    let result = CommandResult {
        found: true,
        status: OnlineStatus::Failed as i32,
        error_code: ErrorCode::Expired as i32,
        result_payload: ResponsePayload {
            error_code: ErrorCode::Expired as i32,
            ..Default::default()
        }
        .encode_to_vec(),
    };
    assert!(matches!(
        service.handle_from_command_result("r", "c", &result),
        Err(CoreError::Host {
            code: Some(ErrorCode::Expired),
            ..
        })
    ));
    assert!(cache.pending_commands().unwrap().is_empty());
    assert_eq!(cache.get_command("r").unwrap().unwrap().1, "failed");
}

#[test]
fn unicode_host_error_details_are_bounded_without_panicking() {
    let error = response_error(&ResponsePayload {
        error_code: ErrorCode::Conflict as i32,
        error_detail: format!("x{}", "🦀".repeat(60)),
        ..Default::default()
    });
    match error {
        CoreError::Host { code, message } => {
            assert_eq!(code, Some(ErrorCode::Conflict));
            assert_eq!(message, format!("x{}", "🦀".repeat(49)));
        }
        _ => panic!("host error expected"),
    }
}

#[test]
fn source_response_error_reports_protocol_incompatible_for_unknown_wire_error_code() {
    let unknown = source_response_error(&ResponsePayload {
        error_code: 99_999,
        error_detail: "future error".into(),
        ..Default::default()
    });
    assert!(
        matches!(unknown, CoreError::ProtocolIncompatible),
        "unknown wire error code must not panic and must map to ProtocolIncompatible, got {unknown:?}"
    );

    let known = source_response_error(&ResponsePayload {
        error_code: ErrorCode::Conflict as i32,
        error_detail: "source conflict".into(),
        ..Default::default()
    });
    assert!(matches!(
        known,
        CoreError::Source {
            code: Some(ErrorCode::Conflict),
            ref message,
        } if message == "source conflict"
    ));
}

#[test]
fn message_id_is_extracted() {
    let payload = response(whalerein_proto::response_payload::Payload::CommandAccepted(
        CommandAccepted {
            message_id: "m-1".into(),
            delivery_id: "d-1".into(),
        },
    ));
    assert_eq!(message_id_of(&payload).as_deref(), Some("m-1"));
    assert_eq!(delivery_id_of(&payload).as_deref(), Some("d-1"));
    assert!(
        message_id_of(&response(whalerein_proto::response_payload::Payload::Pong(
            Default::default()
        )))
        .is_none()
    );
}

#[test]
fn decodes_command_result_payload_and_message_id() {
    let payload = response(whalerein_proto::response_payload::Payload::Pong(
        Default::default(),
    ));
    let result = CommandResult {
        found: true,
        status: OnlineStatus::Succeeded as i32,
        result_payload: payload.encode_to_vec(),
        error_code: 0,
    };
    assert!(CommandService::decode_command_result(&result)
        .unwrap()
        .is_some());
    let bad = CommandResult {
        found: true,
        status: OnlineStatus::Succeeded as i32,
        result_payload: b"garbage".to_vec(),
        ..Default::default()
    };
    assert!(CommandService::decode_command_result(&bad).is_err());
}

#[test]
fn a_successful_command_result_requires_a_known_payload_variant() {
    // A bodyless success is valid for control commands that have no typed
    // response (queue edit, interrupt, approval decision).
    let success_empty = CommandResult {
        found: true,
        status: OnlineStatus::Succeeded as i32,
        result_payload: Vec::new(),
        error_code: 0,
    };
    assert!(CommandService::decode_command_result(&success_empty)
        .unwrap()
        .is_none());

    // A non-empty payload with no known oneof is a newer/unknown variant:
    // reject it instead of reporting an empty success. Field 99 is unknown
    // to this schema but is a valid protobuf field, so it decodes to a
    // payload with no known variant.
    let unknown_variant = CommandResult {
        found: true,
        status: OnlineStatus::Succeeded as i32,
        result_payload: vec![0x98, 0x06, 0x01],
        error_code: 0,
    };
    let error = CommandService::decode_command_result(&unknown_variant).unwrap_err();
    assert_eq!(error.code(), "invalid_argument");
    assert_eq!(error.exit_code(), 2);
    assert!(
        error.to_string().contains("protocol version"),
        "the error must name the version check: {error}"
    );

    // A genuinely bodyless negative status stays valid: the status itself
    // proves the failure and there is no typed result to decode.
    for status in [
        OnlineStatus::Failed,
        OnlineStatus::Rejected,
        OnlineStatus::HostOffline,
    ] {
        let failed_empty = CommandResult {
            found: true,
            status: status as i32,
            result_payload: Vec::new(),
            error_code: 0,
        };
        assert!(
            CommandService::decode_command_result(&failed_empty)
                .unwrap()
                .is_none(),
            "{status:?}"
        );
    }

    // An unknown oneof is skipped by prost and decodes to no variant; it
    // must fail rather than look like an empty success.
    let unknown_oneof = CommandResult {
        found: true,
        status: OnlineStatus::Succeeded as i32,
        // Field 9999, varint 1: a variant this build does not know.
        result_payload: vec![0xF8, 0xF1, 0x04, 0x01],
        error_code: 0,
    };
    let error = CommandService::decode_command_result(&unknown_oneof).unwrap_err();
    assert_eq!(error.code(), "invalid_argument");
    assert_eq!(error.exit_code(), 2);
    assert!(
        error.to_string().contains("ResponsePayload"),
        "the error must name the payload type: {error}"
    );
}

#[test]
fn encodes_encrypted_frame_as_protobuf_bytes() {
    let frame = channel()
        .seal_request(
            &RequestAad {
                request_id: "r",
                host_id: "h",
                device_id: "d",
                kind: RequestKind::Query,
                command_id: "",
                expires_at_unix_ms: 1,
            },
            b"x",
        )
        .unwrap();
    assert_eq!(encode_encrypted_frame(&frame), frame.encode_to_vec());
}

fn quota_error(retry_after_ms: Option<u32>) -> AccessError {
    let mut error = AccessError::protocol("quota");
    error.status = Some(503);
    error.reason = crate::access::http::QUOTA_EXHAUSTED_REASON.to_owned();
    error.retry_after_ms = retry_after_ms;
    error
}

#[test]
fn a_quota_blocked_heartbeat_backs_off_by_the_hint_and_keeps_renewing() {
    assert_eq!(
        after_heartbeat(&Ok(())),
        Renewal::Continue(HEARTBEAT_INTERVAL)
    );
    assert_eq!(
        after_heartbeat(&Err(AccessError::transport("down"))),
        Renewal::Continue(HEARTBEAT_INTERVAL)
    );
    assert_eq!(
        after_heartbeat(&Err(quota_error(Some(45_000)))),
        Renewal::Continue(Duration::from_secs(45))
    );
    // A missing, tiny or enormous hint stays inside the bounds.
    assert_eq!(
        after_heartbeat(&Err(quota_error(None))),
        Renewal::Continue(HEARTBEAT_INTERVAL)
    );
    assert_eq!(
        after_heartbeat(&Err(quota_error(Some(1)))),
        Renewal::Continue(HEARTBEAT_INTERVAL)
    );
    assert_eq!(
        after_heartbeat(&Err(quota_error(Some(u32::MAX)))),
        Renewal::Continue(QUOTA_BACKOFF_CEILING)
    );
}

#[test]
fn lost_authority_and_terminal_statuses_still_stop_the_renewal() {
    let mut forbidden = AccessError::protocol("forbidden");
    forbidden.status = Some(403);
    forbidden.code = Some(whalerein_proto::ErrorCode::Forbidden);
    assert_eq!(after_heartbeat(&Err(forbidden.clone())), Renewal::Stop);
    assert!(!read_is_transient(&forbidden));
    assert!(CoreError::from(forbidden).device_authorization_lost());
}

#[test]
fn a_quota_blocked_read_is_transient_and_never_lost_authority() {
    let quota = quota_error(Some(1_000));
    assert!(read_is_transient(&quota));
    assert!(read_is_transient(&AccessError::transport("down")));
    assert!(!CoreError::from(quota).device_authorization_lost());
}

#[test]
fn only_wait_session_uses_the_caller_owned_deadline() {
    assert_eq!(
        query_policy(Some(Instant::now())),
        QueryPolicy::CallerDeadline
    );
    assert_eq!(
        query_policy(None),
        QueryPolicy::Read {
            attempt_budget: QUERY_ATTEMPT_BUDGET,
        }
    );
}

#[test]
fn unknown_command_result_enums_are_protocol_mismatches() {
    use whalerein_proto::{LifecycleDisposition, LifecycleReceipt as WireReceipt, QuestionPhase};
    let receipt = |disposition: i32| {
        response(
            whalerein_proto::response_payload::Payload::LifecycleReceipt(WireReceipt {
                session_id: "session".into(),
                operation: "create".into(),
                disposition,
                ..Default::default()
            }),
        )
    };
    // A newer peer's disposition value is a version problem, never a
    // retryable `unknown` result.
    let error = lifecycle_receipt_of(&receipt(99)).unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
    // The known unspecified placeholder keeps the recoverable unknown
    // outcome, while a valid disposition still projects normally.
    let error =
        lifecycle_receipt_of(&receipt(LifecycleDisposition::Unspecified as i32)).unwrap_err();
    assert_eq!(error.code(), "unknown");
    assert_eq!(
        lifecycle_receipt_of(&receipt(LifecycleDisposition::Ready as i32))
            .unwrap()
            .unwrap()
            .disposition,
        "READY"
    );

    let question = |phase: i32, batch_id: &str| {
        response(whalerein_proto::response_payload::Payload::QuestionReceipt(
            whalerein_proto::QuestionReceipt {
                batch_id: batch_id.into(),
                phase,
            },
        ))
    };
    let error = question_receipt_of(&question(99, "batch")).unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible");
    // Known but non-receipt or empty combinations are still ignored.
    for (phase, batch_id) in [
        (QuestionPhase::Unspecified as i32, "batch"),
        (QuestionPhase::QuestionOpen as i32, "batch"),
        (QuestionPhase::QuestionSettled as i32, ""),
    ] {
        assert!(
            question_receipt_of(&question(phase, batch_id))
                .unwrap()
                .is_none(),
            "phase {phase}, batch {batch_id:?}"
        );
    }
    assert_eq!(
        question_receipt_of(&question(QuestionPhase::QuestionSettled as i32, "batch"))
            .unwrap()
            .unwrap()
            .phase,
        "QUESTION_SETTLED"
    );

    // Unknown error codes on a response payload and on a request state are
    // version mismatches, not `internal`.
    let payload = ResponsePayload {
        error_code: 99,
        error_detail: "newer code".into(),
        ..Default::default()
    };
    assert_eq!(
        response_error(&payload).code(),
        "protocol_version_incompatible"
    );
    assert_eq!(
        error_code_of(&RequestState {
            error_code: 99,
            ..Default::default()
        })
        .unwrap_err()
        .code(),
        "protocol_version_incompatible"
    );
    assert_eq!(error_code_of(&RequestState::default()).unwrap(), None);
    assert_eq!(
        error_code_of(&RequestState {
            error_code: ErrorCode::Conflict as i32,
            ..Default::default()
        })
        .unwrap(),
        Some(ErrorCode::Conflict)
    );
}

#[test]
fn unknown_command_status_values_are_protocol_mismatches() {
    // Status values newer than this build must never fold into `Unknown`,
    // which is itself a legitimate (retryable) Host outcome.
    let error = command_status(99).unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(
        command_status(OnlineStatus::Unknown as i32).unwrap(),
        DomainStatus::Unknown
    );
    assert_eq!(command_status(0).unwrap(), DomainStatus::Unknown);
    assert_eq!(
        command_status(OnlineStatus::Succeeded as i32).unwrap(),
        DomainStatus::Succeeded
    );

    let state = |status: i32| RequestState {
        status,
        ..Default::default()
    };
    assert_eq!(
        state_is_proven(&state(99), true).unwrap_err().code(),
        "protocol_version_incompatible"
    );
    assert!(state_is_proven(&state(OnlineStatus::Unknown as i32), false).unwrap());
    assert!(state_is_proven(&state(OnlineStatus::HostAccepted as i32), true).unwrap());
    assert!(!state_is_proven(&state(OnlineStatus::HostAccepted as i32), false).unwrap());

    let cache = Arc::new(Cache::open_in_memory([1; 32]).unwrap());
    let access =
        Arc::new(AccessClient::new(url::Url::parse("http://127.0.0.1:1").unwrap(), None).unwrap());
    let service = CommandService::new(access, cache);
    let result = |status: i32, error_code: i32| CommandResult {
        found: true,
        status,
        error_code,
        result_payload: ResponsePayload::default().encode_to_vec(),
    };
    assert_eq!(
        service
            .handle_from_command_result("r", "c", &result(99, 0))
            .unwrap_err()
            .code(),
        "protocol_version_incompatible"
    );
    assert_eq!(
        service
            .handle_from_command_result("r", "c", &result(OnlineStatus::Succeeded as i32, 99))
            .unwrap_err()
            .code(),
        "protocol_version_incompatible"
    );
    // A known terminal failure without an error code keeps its stable Host
    // error; a zero error code means "no code".
    assert_eq!(
        service
            .handle_from_command_result("r", "c", &result(OnlineStatus::Failed as i32, 0))
            .unwrap_err()
            .code(),
        "internal"
    );
}
