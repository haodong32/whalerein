//! SEC-2: `RequestKind` must agree with the decrypted `RequestPayload` class.
//!
//! Read/observation payloads belong on the transient QUERY lane; control
//! operations belong on the durable COMMAND lane. The Host can only see the
//! payload after authenticating and decrypting the frame, so `HostRouter`
//! enforces the correspondence there, before device activity, journal writes or
//! operation dispatch. These fixtures seal frames explicitly so a control
//! payload can be offered under QUERY (and a query payload under COMMAND)
//! without the lane-aware fixture helpers hiding the mismatch.

use super::*;

const COMMAND_REQUIRES_COMMAND: &str = "command payload requires command request kind";
const QUERY_REQUIRES_QUERY: &str = "query payload requires query request kind";

/// Seal `payload` as a QUERY-kind request. The envelope kind and the AAD kind
/// both say QUERY, so decryption succeeds; only the payload/kind rule can
/// reject it. A non-empty `command_id` is deliberately allowed through so the
/// test can prove a client-supplied command identity cannot launder the lane.
async fn sealed_as_query(
    router: &HostRouter,
    device: &mut Device,
    request_id: &str,
    command_id: &str,
    payload: RequestPayload,
) -> HostResult {
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad_with_command(device, request_id, command_id, expires);
    let frame = device.seal(&aad, &payload);
    let mut request = request(
        request_id,
        RequestKind::Query,
        device,
        frame.encode_to_vec(),
    );
    request.command_id = command_id.to_string();
    request.expires_at_unix_ms = expires;
    router
        .handle(request)
        .await
        .expect("a framed query request is answered")
}

fn assert_kind_rejected(result: &HostResult, detail: &str) {
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32,
        "{result:?}"
    );
    assert_eq!(
        result.error_code,
        ErrorCode::InvalidArgument as i32,
        "{result:?}"
    );
    assert_eq!(result.error_message, detail, "{result:?}");
    assert!(
        result.result_body.is_empty(),
        "a rejected request carries no result body: {result:?}"
    );
    assert!(
        result.result_reference.is_none(),
        "a rejected request carries no result reference: {result:?}"
    );
}

async fn listed_sessions(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
) -> Vec<whalerein_proto::SessionSummary> {
    let response = query(
        router,
        device,
        id,
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let Some(response_payload::Payload::SessionList(list)) = response.payload else {
        panic!("expected a session list, got {response:?}");
    };
    list.sessions
}

/// The red regression: a `SendMessage` sealed under `RequestKind::Query` used
/// to be decrypted and dispatched through `HostRouter::operation` (the adapter
/// received the prompt and Hub journaled an operation). It must instead be a
/// deterministic protocol rejection with no dispatch, journal row or prompt.
#[tokio::test]
async fn send_message_sealed_as_query_is_rejected_before_dispatch() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "kind-send").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();

    let result = sealed_as_query(
        &router,
        &mut device,
        "q-send-smuggled",
        "",
        send_command_payload(&session),
    )
    .await;
    assert_kind_rejected(&result, COMMAND_REQUIRES_COMMAND);
    assert!(
        adapter.sent_inputs("kind-send").is_empty(),
        "a query envelope must not deliver a prompt to the source"
    );
    assert!(
        hub.recover(&device_id, "q-send-smuggled")
            .expect("recover")
            .is_none(),
        "a query envelope must not journal an operation"
    );
    // The rejection is lane-specific, not payload-specific: the same control
    // payload on the durable COMMAND lane still reaches the source and journal.
    let accepted = command_host_with_id(
        &router,
        &mut device,
        "c-send-smuggled",
        "cmd-send-smuggled",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        accepted.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{accepted:?}"
    );
    assert_eq!(adapter.sent_inputs("kind-send").len(), 1);
    assert!(
        hub.recover(&device_id, "cmd-send-smuggled")
            .expect("recover")
            .is_some(),
        "the command lane persists its terminal journal row"
    );
    // A protocol rejection does not fence the channel: a legitimate read still
    // succeeds on the same session.
    assert_eq!(
        listed_sessions(&router, &mut device, "q-send-after")
            .await
            .len(),
        1
    );
}

/// A client-supplied `command_id` on a QUERY envelope must not turn a control
/// payload into a journal key or bypass the lane rule.
#[tokio::test]
async fn a_client_supplied_command_id_does_not_launder_a_query_envelope() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "kind-launder").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();

    let result = sealed_as_query(
        &router,
        &mut device,
        "q-launder",
        "cmd-laundered",
        send_command_payload(&session),
    )
    .await;
    assert_kind_rejected(&result, COMMAND_REQUIRES_COMMAND);
    assert!(adapter.sent_inputs("kind-launder").is_empty());
    assert!(
        hub.recover(&device_id, "cmd-laundered")
            .expect("recover")
            .is_none(),
        "the embedded command id must not create a journal row through a query"
    );
    assert!(hub
        .recover(&device_id, "q-launder")
        .expect("recover")
        .is_none());
}

/// Representative operation payloads under QUERY: send, create, fork,
/// interrupt and approval resolution. Each must be rejected with no adapter
/// effect and no journal row; only the original synthetic session remains.
#[tokio::test]
async fn control_payloads_sealed_as_query_are_rejected_without_operation_effects() {
    let (hub, router, mut device) = fixture().await;
    let spec = shared_spec("kind-controls").with_approval(crate::ApprovalRequest {
        native_id: "approval-kind".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-kind".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        native_guard: "guard-kind".into(),
    });
    let adapter = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();

    // Resolve real targets through legitimate query payloads so each control
    // payload is valid on its own terms and would have had an effect pre-fix.
    let catalog = query(
        &router,
        &mut device,
        "q-control-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(Default::default())),
        },
    )
    .await;
    let Some(response_payload::Payload::SourceCatalog(catalog)) = catalog.payload else {
        panic!("expected a source catalog, got {catalog:?}");
    };
    let agent_id = catalog.instances[0].agent_id.clone();
    let approvals = query(
        &router,
        &mut device,
        "q-control-approvals",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::ApprovalList(approvals)) = approvals.payload else {
        panic!("expected an approval list, got {approvals:?}");
    };
    let approval = approvals
        .approvals
        .into_iter()
        .next()
        .expect("one pending approval");

    let cases: Vec<(&str, RequestPayload)> = vec![
        ("q-control-send", send_command_payload(&session)),
        (
            "q-control-create",
            RequestPayload {
                payload: Some(request_payload::Payload::CreateSession(
                    whalerein_proto::CreateSession {
                        agent_id: agent_id.clone(),
                        ..Default::default()
                    },
                )),
            },
        ),
        (
            "q-control-fork",
            RequestPayload {
                payload: Some(request_payload::Payload::ForkSession(
                    whalerein_proto::ForkSession {
                        session_id: session.clone(),
                    },
                )),
            },
        ),
        (
            "q-control-interrupt",
            RequestPayload {
                payload: Some(request_payload::Payload::Interrupt(
                    whalerein_proto::Interrupt {
                        session_id: session.clone(),
                    },
                )),
            },
        ),
        (
            "q-control-approval",
            RequestPayload {
                payload: Some(request_payload::Payload::ResolveApproval(
                    whalerein_proto::ResolveApproval {
                        approval_id: approval.approval_id.clone(),
                        decision: whalerein_proto::ApprovalDecision::Approve as i32,
                        expected_digest: approval.digest.clone(),
                        expected_version: approval.version,
                    },
                )),
            },
        ),
    ];

    for (request_id, payload) in cases {
        let result = sealed_as_query(&router, &mut device, request_id, "", payload).await;
        assert_kind_rejected(&result, COMMAND_REQUIRES_COMMAND);
        assert!(
            hub.recover(&device_id, request_id)
                .expect("recover")
                .is_none(),
            "{request_id}: a query payload must not create a journal row"
        );
    }

    assert!(
        adapter.sent_inputs("kind-controls").is_empty(),
        "no prompt may be delivered"
    );
    assert_eq!(
        adapter.create_count("kind-controls"),
        0,
        "no session created"
    );
    assert_eq!(
        adapter.execute_count("kind-controls"),
        0,
        "no fork or interrupt may execute"
    );
    assert_eq!(
        adapter.resolve_count("kind-controls"),
        0,
        "no approval may be resolved"
    );
    assert_eq!(
        listed_sessions(&router, &mut device, "q-control-after")
            .await
            .len(),
        1,
        "only the original synthetic session exists"
    );
}

/// The correspondence is bidirectional: a query payload sealed on the durable
/// COMMAND lane is not a control command and must not enter `operation` or the
/// command journal.
#[tokio::test]
async fn query_only_payloads_on_the_command_lane_are_rejected_without_journal_rows() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "kind-query-read").await;
    establish(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();

    let cases: Vec<(&str, &str, RequestPayload)> = vec![
        (
            "c-list-as-command",
            "cmd-list-as-command",
            RequestPayload {
                payload: Some(request_payload::Payload::ListSessions(ListSessions {
                    instance_id: None,
                    ..Default::default()
                })),
            },
        ),
        (
            "c-snapshot-as-command",
            "cmd-snapshot-as-command",
            RequestPayload {
                payload: Some(request_payload::Payload::GetRuntimeSnapshot(
                    Default::default(),
                )),
            },
        ),
        (
            "c-approvals-as-command",
            "cmd-approvals-as-command",
            RequestPayload {
                payload: Some(request_payload::Payload::ListApprovals(
                    whalerein_proto::ListApprovals {
                        session_id: String::new(),
                    },
                )),
            },
        ),
    ];

    for (request_id, command_id, payload) in cases {
        let result =
            command_host_with_id(&router, &mut device, request_id, command_id, payload).await;
        assert_kind_rejected(&result, QUERY_REQUIRES_QUERY);
        assert!(
            hub.recover(&device_id, command_id)
                .expect("recover")
                .is_none(),
            "{request_id}: a query payload writes no command journal row"
        );
    }
    assert!(adapter.sent_inputs("kind-query-read").is_empty());
}

/// Legitimate QUERY payloads (catalog/list, history page, observation watch,
/// version checks, unwatch and runtime snapshot) keep working on the query
/// lane and never create journal rows.
#[tokio::test]
async fn legitimate_query_payloads_still_serve_on_the_query_lane() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "kind-reads").await;
    establish(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();

    let sessions = listed_sessions(&router, &mut device, "q-kind-list").await;
    assert_eq!(sessions.len(), 1);
    let session = sessions[0].session_id.clone();

    let history = query(
        &router,
        &mut device,
        "q-kind-history",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: session.clone(),
                    max_messages: 10,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert!(
        matches!(
            history.payload,
            Some(response_payload::Payload::HistoryPage(_))
        ),
        "{history:?}"
    );

    let watch_id = open_watch(&router, &mut device, "q-kind-watch", &session).await;
    let versions = query(
        &router,
        &mut device,
        "q-kind-versions",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::VersionChecks(checks)) = versions.payload else {
        panic!("expected version checks, got {versions:?}");
    };
    assert!(!checks.checks.is_empty());
    assert_eq!(checks.checks[0].watch_id, watch_id);
    close_watch(&router, &mut device, "q-kind-unwatch", &watch_id).await;

    let snapshot = query(
        &router,
        &mut device,
        "q-kind-snapshot",
        RequestPayload {
            payload: Some(request_payload::Payload::GetRuntimeSnapshot(
                Default::default(),
            )),
        },
    )
    .await;
    assert!(
        matches!(
            snapshot.payload,
            Some(response_payload::Payload::RuntimeSnapshot(_))
        ),
        "{snapshot:?}"
    );

    for id in [
        "q-kind-list",
        "q-kind-history",
        "q-kind-watch",
        "q-kind-versions",
        "q-kind-unwatch",
        "q-kind-snapshot",
    ] {
        assert!(
            hub.recover(&device_id, id).expect("recover").is_none(),
            "{id}: a read query must not create a journal row"
        );
    }
    assert!(adapter.sent_inputs("kind-reads").is_empty());
}

/// Durable control payloads keep their normal COMMAND-lane behavior: accepted,
/// executed once, and journaled for recovery.
#[tokio::test]
async fn durable_command_payloads_are_accepted_on_the_command_lane() {
    let (hub, router, mut device) = fixture().await;
    let spec = shared_spec("kind-commands").with_approval(crate::ApprovalRequest {
        native_id: "approval-cmd".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-cmd".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        native_guard: "guard-cmd".into(),
    });
    let adapter = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();

    let catalog = query(
        &router,
        &mut device,
        "q-cmd-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(Default::default())),
        },
    )
    .await;
    let Some(response_payload::Payload::SourceCatalog(catalog)) = catalog.payload else {
        panic!("expected a source catalog, got {catalog:?}");
    };
    let agent_id = catalog.instances[0].agent_id.clone();
    let approvals = query(
        &router,
        &mut device,
        "q-cmd-approvals",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::ApprovalList(approvals)) = approvals.payload else {
        panic!("expected an approval list, got {approvals:?}");
    };
    let approval = approvals
        .approvals
        .into_iter()
        .next()
        .expect("one pending approval");

    let cases: Vec<(&str, &str, RequestPayload)> = vec![
        ("c-cmd-send", "cmd-send", send_command_payload(&session)),
        (
            "c-cmd-create",
            "cmd-create",
            RequestPayload {
                payload: Some(request_payload::Payload::CreateSession(
                    whalerein_proto::CreateSession {
                        agent_id,
                        ..Default::default()
                    },
                )),
            },
        ),
        (
            "c-cmd-fork",
            "cmd-fork",
            RequestPayload {
                payload: Some(request_payload::Payload::ForkSession(
                    whalerein_proto::ForkSession {
                        session_id: session.clone(),
                    },
                )),
            },
        ),
        (
            "c-cmd-interrupt",
            "cmd-interrupt",
            RequestPayload {
                payload: Some(request_payload::Payload::Interrupt(
                    whalerein_proto::Interrupt {
                        session_id: session.clone(),
                    },
                )),
            },
        ),
        (
            "c-cmd-approval",
            "cmd-approval",
            RequestPayload {
                payload: Some(request_payload::Payload::ResolveApproval(
                    whalerein_proto::ResolveApproval {
                        approval_id: approval.approval_id.clone(),
                        decision: whalerein_proto::ApprovalDecision::Approve as i32,
                        expected_digest: approval.digest.clone(),
                        expected_version: approval.version,
                    },
                )),
            },
        ),
    ];

    for (request_id, command_id, payload) in cases {
        let result =
            command_host_with_id(&router, &mut device, request_id, command_id, payload).await;
        assert_eq!(
            result.status,
            whalerein_proto::OnlineStatus::Succeeded as i32,
            "{request_id}: {result:?}"
        );
        let recovered = hub
            .recover(&device_id, command_id)
            .expect("recover")
            .unwrap_or_else(|| panic!("{request_id}: command lane must journal its row"));
        assert_eq!(
            recovered.state,
            crate::ReceiptState::Confirmed,
            "{request_id}"
        );
    }

    assert_eq!(adapter.sent_inputs("kind-commands").len(), 1);
    assert_eq!(adapter.create_count("kind-commands"), 1);
    assert_eq!(adapter.resolve_count("kind-commands"), 1);
}
