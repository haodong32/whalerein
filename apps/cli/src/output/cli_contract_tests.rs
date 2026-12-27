use super::*;
use whalerein_core::api::{CommandHandle, OnlineStatus};
use whalerein_proto::ALL_ERROR_CODES;

fn lifecycle(reason: &str) -> CommandHandle {
    CommandHandle {
        request_id: "r-1".into(),
        command_id: "c-1".into(),
        status: OnlineStatus::Succeeded,
        model_selection: None,
        message_id: None,
        delivery_id: None,
        lifecycle_receipt: Some(whalerein_core::api::LifecycleReceipt {
            session_id: String::new(),
            parent_session_id: None,
            operation: "create".into(),
            disposition: "FAILED".into(),
            warning_code: None,
            operation_id: Some("op-1".into()),
            phase: Some("PREFLIGHT".into()),
            reason_code: Some(reason.into()),
            retryable: true,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
            session: None,
        }),
        question_receipt: None,
    }
}

#[test]
fn local_core_errors_keep_their_code_and_exit_in_the_cli_outcome() {
    use whalerein_core::CoreError::*;

    for (error, code, exit) in [
        (Config("fixture".into()), "invalid_configuration", 2),
        (PairingCancelled, "cancelled", 2),
        (NotPaired, "not_paired", 4),
        (Revoked, "revoked", 4),
        (HostOffline, "host_offline", 5),
        (HostRejected, "rejected", 6),
        (Timeout, "timeout", 7),
        (UnknownResult, "unknown", 7),
        (DeviceQuotaExceeded, "device_quota_exceeded", 8),
        (Cache("fixture".into()), "cache_error", 1),
        (Security("fixture".into()), "security_error", 1),
    ] {
        let outcome = core_error_outcome(&Command::Hosts, error);
        let error = outcome.error.unwrap();
        assert_eq!(error.code, code);
        if code == "device_quota_exceeded" {
            assert_eq!(error.action, "manage_devices");
        }
        assert_eq!(outcome.exit, exit, "{code}");
    }
}

#[test]
fn device_quota_local_failures_never_project_a_retry_action() {
    // `device_quota_exceeded` is a Cloud-only Core code, so the shared wire
    // action table cannot classify it. Every CLI local-failure projection must
    // still agree with `CoreError::action()` instead of falling back to
    // `retry`, because retrying the same pairing cannot free a device slot.
    let outcome = CliOutcome::local_failure(
        &Command::Hosts,
        "device_quota_exceeded",
        "workspace device quota is exhausted",
        8,
    );
    let envelope = outcome.to_json();
    assert_eq!(envelope["error"]["code"], "device_quota_exceeded");
    assert_eq!(envelope["error"]["action"], "manage_devices");
    assert_eq!(outcome.exit, 8);
    assert_eq!(
        error_action("device_quota_exceeded"),
        whalerein_core::CoreError::DeviceQuotaExceeded.action()
    );
}

#[test]
fn the_cli_error_contract_matches_the_proto_json_table() {
    use whalerein_core::CoreError::{Api, Host};

    let table: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../proto/v1/error_codes.json"
    )))
    .unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for entry in table["codes"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let exit = entry["exitCode"].as_u64().unwrap() as u8;
        let action = entry["action"].as_str().unwrap();
        assert_eq!(error_action(name), action, "action for {name}");
        let wire = whalerein_proto::ErrorCode::from_str_name(name).expect(name);
        assert_eq!(whalerein_core::api::error_code_exit_code(wire), exit);
        assert_eq!(whalerein_core::api::error_code_action(wire), action);
        assert_eq!(wire.as_str_name(), name);
        for (error, layer) in [
            (
                Api {
                    code: Some(wire),
                    message: "fixture".into(),
                },
                "access",
            ),
            (
                Host {
                    code: Some(wire),
                    message: "fixture".into(),
                },
                "host",
            ),
        ] {
            let outcome = core_error_outcome(&Command::Hosts, error);
            let envelope = outcome.to_json();
            assert_eq!(outcome.exit, exit, "{name}");
            assert_eq!(envelope["error"]["code"], name);
            assert_eq!(envelope["error"]["action"], action);
            assert_eq!(envelope["error"]["layer"], layer);
        }
        seen.insert(name.to_owned());
    }
    assert_eq!(seen.len(), whalerein_proto::ALL_ERROR_CODES.len());
    for code in whalerein_proto::ALL_ERROR_CODES {
        assert!(seen.contains(code.as_str_name()), "{}", code.as_str_name());
    }
}

#[test]
fn upgrade_codes_are_terminal_and_never_suggest_a_retry() {
    for error in [
        whalerein_core::CoreError::Unsupported,
        whalerein_core::CoreError::ProtocolIncompatible,
        whalerein_core::CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
            message: "old peer".into(),
        },
        whalerein_core::CoreError::Host {
            code: Some(whalerein_proto::ErrorCode::UnsupportedCapability),
            message: "no capability".into(),
        },
    ] {
        let outcome = core_error_outcome(&Command::Hosts, error);
        assert_eq!(outcome.exit, 9);
        let value = outcome.to_json();
        assert_eq!(value["error"]["action"], "upgrade");
        let message = value["error"]["message"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(message.contains("upgrade"), "{message}");
        assert!(!message.contains("retry later"), "{message}");
        assert!(!message.contains("please retry"), "{message}");
        assert!(
            message.contains("do not retry") || !message.contains("retry"),
            "{message}"
        );
    }
}

#[test]
fn rebuilt_host_identity_guidance_names_the_recovery_commands() {
    let outcome = core_error_outcome(
        &Command::Hosts,
        whalerein_core::CoreError::Security("peer key mismatch".into()),
    );
    assert_eq!(outcome.exit, 1);
    let value = outcome.to_json();
    assert_eq!(value["error"]["action"], "retry");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("revoke --yes"), "{message}");
    assert!(message.contains("forget --local-only --yes"), "{message}");
    assert!(message.contains("host connect --invite-stdin"), "{message}");
}

#[test]
fn lifecycle_reasons_preserve_wrapped_wire_codes() {
    // PROCESS_INTERRUPTED is an availability failure, never a silent
    // success and never a retry suggestion.
    let handle = lifecycle("PROCESS_INTERRUPTED");
    assert_eq!(lifecycle_exit_code(&handle), 5);
    assert_eq!(lifecycle_error_code(&handle), "operation_failed");
    assert_eq!(error_action(lifecycle_error_code(&handle)), "retry");
    // Every wire code decodes through the PREFLIGHT_/NATIVE_ prefixes.
    for code in ALL_ERROR_CODES {
        let upper = code.as_str_name().to_ascii_uppercase();
        for prefix in ["PREFLIGHT_", "NATIVE_"] {
            let reason = format!("{prefix}{upper}");
            assert_eq!(
                lifecycle_reason_exit_code(&reason),
                whalerein_core::api::error_code_exit_code(code),
                "{reason}"
            );
        }
    }
}

#[test]
fn every_lifecycle_reason_maps_to_a_documented_exit_code() {
    for (reason, exit) in [
        ("INVALID_ARGUMENT", 2),
        ("PREFLIGHT_INVALID_ARGUMENT", 2),
        ("WORKSPACE_NOT_FOUND", 3),
        ("PRESET_NOT_FOUND", 3),
        ("SOURCE_NOT_FOUND", 3),
        ("PREFLIGHT_NOT_FOUND", 3),
        ("WORKSPACE_UNAVAILABLE", 8),
        ("PRESET_UNAVAILABLE", 8),
        ("SOURCE_NO_COMPLETE_TURN", 8),
        ("PREFLIGHT_CONFLICT", 8),
        ("PREFLIGHT_UNSUPPORTED_CAPABILITY", 9),
        ("PREFLIGHT_PROTOCOL_VERSION_INCOMPATIBLE", 9),
        ("PREFLIGHT_UNAVAILABLE", 5),
        ("PREFLIGHT_EXPIRED", 7),
        ("NATIVE_CONFLICT", 8),
        ("NATIVE_UNAVAILABLE", 5),
        ("NATIVE_INTERNAL", 1),
        ("NATIVE_EXPIRED", 7),
        ("NATIVE_PAYLOAD_TOO_LARGE", 5),
        ("NATIVE_SOMETHING_NEW", 5),
        ("PREFLIGHT_SOMETHING_NEW", 5),
        ("UNKNOWN_REASON", 5),
    ] {
        assert_eq!(lifecycle_reason_exit_code(reason), exit, "{reason}");
        let mut handle = lifecycle(reason);
        assert_eq!(lifecycle_exit_code(&handle), exit, "{reason}");
        handle.lifecycle_receipt = None;
        assert_eq!(lifecycle_exit_code(&handle), 0);
    }
    // UNKNOWN never claims success even with a benign reason.
    let mut handle = lifecycle("UNKNOWN_REASON");
    handle.lifecycle_receipt.as_mut().unwrap().disposition = "UNKNOWN".into();
    assert_eq!(lifecycle_exit_code(&handle), 7);
}

#[test]
fn lifecycle_exit_codes_match_wire_conflict_and_capability_rules() {
    // The audit found PREFLIGHT_CONFLICT falling through to 5 while WIRE
    // requires conflict to be 8, and unsupported capability to be 9.
    assert_eq!(lifecycle_reason_exit_code("PREFLIGHT_CONFLICT"), 8);
    assert_eq!(
        lifecycle_reason_exit_code("PREFLIGHT_UNSUPPORTED_CAPABILITY"),
        9
    );
    assert_ne!(lifecycle_reason_exit_code("PREFLIGHT_CONFLICT"), 5);
    for code in ALL_ERROR_CODES {
        let reason = format!("PREFLIGHT_{}", code.as_str_name().to_ascii_uppercase());
        assert_eq!(
            lifecycle_reason_exit_code(&reason),
            whalerein_core::api::error_code_exit_code(code),
            "{reason}"
        );
        let reason = format!("NATIVE_{}", code.as_str_name().to_ascii_uppercase());
        assert_eq!(
            lifecycle_reason_exit_code(&reason),
            whalerein_core::api::error_code_exit_code(code),
            "{reason}"
        );
    }
}

#[test]
fn human_fields_escape_layout_and_terminal_control_characters() {
    assert_eq!(sanitize_field("plain"), "plain");
    assert_eq!(sanitize_field("a\tb"), "a\\tb");
    assert_eq!(sanitize_field("a\nb"), "a\\nb");
    assert_eq!(sanitize_field("a\rb"), "a\\rb");
    assert_eq!(sanitize_field("a\u{7}b"), "a\\u{7}b");
    // CSI color and OSC title sequences are removed entirely.
    assert_eq!(sanitize_field("\u{1b}[31mred\u{1b}[0m"), "red");
    assert_eq!(sanitize_field("\u{1b}]0;title\u{7}text"), "text");
    assert!(!sanitize_field("\u{1b}[2J\u{1b}[H").contains('\u{1b}'));
    // CJK is preserved; it is content, not control.
    assert_eq!(sanitize_field("办公室"), "办公室");
}

#[test]
fn cjk_width_is_two_columns_and_padding_uses_columns() {
    assert_eq!(display_width("ab"), 2);
    assert_eq!(display_width("办公室"), 6);
    assert_eq!(display_width("a办"), 3);
    assert_eq!(pad_cell("办公室", 6), "办公室");
    assert_eq!(pad_cell("ab", 6), "ab    ");
    assert_eq!(pad_cell("办公室", 2), "办公室");
    // A sanitized field counts the escaped form, not the raw control bytes.
    assert_eq!(display_width(&sanitize_field("a\tb")), 4);
}

fn catalog() -> ModelCatalog {
    // Provider/entry/failure structs are private to Core's public API, so
    // build the catalog from its documented JSON shape.
    serde_json::from_value(serde_json::json!({
        "default_selection": {"provider": "prov", "model": "m-1", "effort": null},
        "groups": [{
            "id": "prov",
            "name": "Provider",
            "models": [{
                "id": "办公室-model",
                "name": "Office",
                "efforts": [],
                "default_effort": "high",
            }],
        }],
        "failures": [{"id": "other", "name": "Other", "code": "unavailable"}],
        "effect_scope": "session",
        "complete": false,
    }))
    .unwrap()
}

#[test]
fn model_catalog_renders_a_table_with_actionable_failures() {
    let text = render_models(&catalog());
    assert!(text.contains("default: prov m-1"), "{text}");
    assert!(text.contains("MODEL"), "{text}");
    assert!(text.contains("PROVIDER\tEFFORT"), "{text}");
    assert!(text.contains("办公室-model\tprov\tdefault=high"), "{text}");
    assert!(
        text.contains("provider other unavailable (unavailable)"),
        "{text}"
    );
    assert!(text.contains("Catalog is incomplete"));
    assert!(!text.contains('{'));
    let empty: ModelCatalog = serde_json::from_value(serde_json::json!({
        "default_selection": null,
        "groups": [],
        "failures": [],
        "effect_scope": "",
        "complete": true,
    }))
    .unwrap();
    let empty = render_models(&empty);
    assert!(empty.contains("No models advertised"), "{empty}");
    assert!(!empty.trim().is_empty());
    assert!(!empty.contains("[]"));
}

#[test]
fn session_model_and_queue_human_output_never_prints_pretty_json() {
    let model = SessionModel {
        pending: None,
        last_used: None,
        default_selection: None,
        default_is_fallback: true,
        next: None,
        pending_known: false,
    };
    let text = render_session_model(&model);
    assert!(text.contains("next: (none)"));
    assert!(text.contains("fallback"));
    assert!(text.contains("model set <session-id>"));
    assert!(!text.contains('{'));
    let queue = PendingQueue {
        session_id: "session-1".into(),
        available: false,
        running: false,
        items: vec![],
    };
    let text = render_queue(&queue);
    assert!(text.contains("Queue unavailable for session session-1"));
    assert!(text.contains("retry"));
    let available = PendingQueue {
        available: true,
        ..queue
    };
    let text = render_queue(&available);
    assert!(text.contains("No queued prompts"), "{text}");
    assert!(!text.contains("[]"));
}

fn approval(state: &str, decision: &str) -> whalerein_core::api::ApprovalInfo {
    whalerein_core::api::ApprovalInfo {
        approval_id: "approval-1".into(),
        session_id: "session-1".into(),
        tool_name: "bash".into(),
        call_id: "call-1".into(),
        reason: "review\tthe command".into(),
        digest: vec![1; 32],
        version: 3,
        expires_at_unix_ms: 9,
        state: state.into(),
        decision: decision.into(),
        instance_id: String::new(),
        review_action: "Change one file".into(),
        review_target: "Sources/App.swift".into(),
        review_impact: "Replaces the selected file content.".into(),
        review_availability: "complete".into(),
    }
}

#[test]
fn approval_read_json_and_human_use_the_wire_state_casing() {
    for state in [
        "APPROVAL_STATE_PENDING",
        "APPROVAL_STATE_APPROVED",
        "APPROVAL_STATE_REJECTED",
        "APPROVAL_STATE_EXPIRED",
        "APPROVAL_STATE_UNAVAILABLE",
    ] {
        let info = approval(state, "APPROVAL_DECISION_UNSPECIFIED");
        let value = approval_data(&info);
        // One APPROVAL_STATE_* vocabulary shared with the tail state JSON.
        assert_eq!(value["approval"]["state"], state);
        assert_eq!(
            value["approval"]["decision"],
            "APPROVAL_DECISION_UNSPECIFIED"
        );
        assert!(
            value.get("state").is_none(),
            "no second casing at the top level"
        );
        let text = render_approval(&info);
        assert!(text.contains(&format!("state: {state}")), "{text}");
        assert!(text.contains("decision: APPROVAL_DECISION_UNSPECIFIED"));
        assert!(text.contains("approval: approval-1"));
        assert!(text.contains("tool: bash"));
        assert!(text.contains("version: 3"));
        assert!(text.contains(&format!("digest: {}", "01".repeat(32))));
        assert!(text.contains("call: call-1"));
        // Hostile reason text cannot break the line or inject ANSI.
        assert!(text.contains("review\\tthe command"), "{text}");
        assert!(!text.contains('\u{1b}'));
    }
    let decided = approval("APPROVAL_STATE_APPROVED", "APPROVAL_DECISION_APPROVE");
    assert_eq!(
        approval_data(&decided)["approval"]["decision"],
        "APPROVAL_DECISION_APPROVE"
    );
    assert!(render_approval(&decided).contains("decision: APPROVAL_DECISION_APPROVE"));
    let text = render_approvals(&[approval("APPROVAL_STATE_PENDING", "x")], "host-1");
    assert!(text.contains("review\\tthe command"), "{text}");
    assert!(text.contains("review: complete"), "{text}");
    assert!(
        text.contains("approval reject approval-1 --host host-1"),
        "{text}"
    );
}

#[test]
fn approval_review_states_the_limitation_instead_of_claiming_a_full_review() {
    let mut incomplete = approval("APPROVAL_STATE_PENDING", "APPROVAL_DECISION_UNSPECIFIED");
    incomplete.review_availability = "incomplete".into();
    incomplete.review_impact = String::new();
    let text = render_approval(&incomplete);
    assert!(text.contains("review: incomplete"), "{text}");
    assert!(text.contains("action: Change one file"), "{text}");
    assert!(text.contains("target: Sources/App.swift"), "{text}");
    assert!(!text.contains("impact:"), "{text}");
    assert!(text.contains("review limitation:"), "{text}");
    assert!(text.contains("not fully reviewed"), "{text}");

    // An absent projection is unavailable, not complete, and no fact is
    // reconstructed from the tool name or reason.
    let mut absent = approval("APPROVAL_STATE_PENDING", "APPROVAL_DECISION_UNSPECIFIED");
    absent.review_action = String::new();
    absent.review_target = String::new();
    absent.review_impact = String::new();
    absent.review_availability = String::new();
    let text = render_approval(&absent);
    assert!(text.contains("review: unavailable"), "{text}");
    assert!(text.contains("review limitation:"), "{text}");
    assert!(!text.contains("action:"), "{text}");
    assert!(!text.contains("target:"), "{text}");
    assert!(!text.contains("impact:"), "{text}");

    // A complete token with an empty essential fact still states the
    // limitation rather than implying a full review.
    let mut empty_fact = approval("APPROVAL_STATE_PENDING", "APPROVAL_DECISION_UNSPECIFIED");
    empty_fact.review_target = String::new();
    let text = render_approval(&empty_fact);
    assert!(text.contains("review: complete"), "{text}");
    assert!(text.contains("review limitation:"), "{text}");
    assert!(!text.contains("target:"), "{text}");
}

#[test]
fn approval_review_renders_already_masked_facts_verbatim() {
    let mut info = approval("APPROVAL_STATE_PENDING", "APPROVAL_DECISION_UNSPECIFIED");
    info.review_action = "Change [REDACTED] credential scope".into();
    info.review_target = "Sources/[REDACTED].swift".into();
    info.review_impact = "Rotates [REDACTED]; secrets stay masked.".into();
    let text = render_approval(&info);
    assert!(
        text.contains("action: Change [REDACTED] credential scope"),
        "{text}"
    );
    assert!(text.contains("target: Sources/[REDACTED].swift"), "{text}");
    assert!(
        text.contains("impact: Rotates [REDACTED]; secrets stay masked."),
        "{text}"
    );
    assert!(!text.contains("synthetic-raw-argument"), "{text}");
    // The detail and list paths carry the same supplied facts.
    let list = render_approvals(&[info], "host-1");
    assert!(list.contains("action: Change [REDACTED] credential scope"));
    assert!(list.contains("target: Sources/[REDACTED].swift"));
}

#[test]
fn pairing_history_human_output_is_a_stable_table() {
    let empty = render_pairing_history(&[]);
    assert!(empty.contains("No retained pairing records"), "{empty}");
    assert!(
        empty.contains("whalerein host connect --invite-stdin"),
        "{empty}"
    );
    let records = vec![
        PairingHistoryRecord {
            claim_id: "claim-1".into(),
            host_id: "host-1".into(),
            fingerprint: "aa".repeat(32),
            status: "committed".into(),
        },
        PairingHistoryRecord {
            claim_id: "claim\t2".into(),
            host_id: "host\u{1b}[31m2".into(),
            fingerprint: "bb".repeat(32),
            status: "unconfirmed_revoked".into(),
        },
    ];
    let text = render_pairing_history(&records);
    assert!(text.contains("CLAIM\tHOST\tSTATUS\tFINGERPRINT"), "{text}");
    assert!(text.contains("claim-1\thost-1\tcommitted\t"), "{text}");
    assert!(text.contains("claim\\t2"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
    assert!(text.contains("manual verification"), "{text}");
    assert!(text.contains("unconfirmed_revoked"), "{text}");
    // No token or key material is part of a retained record.
    assert!(!text.contains("token"));
    assert!(!text.contains("private key"));
}

#[test]
fn archived_sessions_hide_by_default_and_render_on_request() {
    let session = |id: &str, archived: bool| whalerein_core::api::SessionSummary {
        session_id: id.into(),
        title: format!("title-{id}"),
        cwd: "/work".into(),
        created_at_unix_ms: 1,
        updated_at_unix_ms: 2,
        running: false,
        agent_available: true,
        blank: false,
        parent_session_id: String::new(),
        origin: "cli".into(),
        history_cursor: String::new(),
        source_capabilities: None,
        instance_id: String::new(),
        queued_prompts: 0,
        archived,
        needs_confirmation: false,
    };
    let mut list = SessionList {
        sessions: vec![session("live-1", false), session("archived-1", true)],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 1,
        workspaces: vec![],
    };
    retain_visible_sessions(&mut list, false);
    assert_eq!(
        list.sessions
            .iter()
            .map(|entry| entry.session_id.as_str())
            .collect::<Vec<_>>(),
        ["live-1"]
    );
    let mut all = SessionList {
        sessions: vec![session("live-1", false), session("archived-1", true)],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 1,
        workspaces: vec![],
    };
    retain_visible_sessions(&mut all, true);
    let text = render_sessions(&all, all.sessions.len(), None);
    assert!(text.contains("STATUS"), "{text}");
    assert!(text.contains("unknown\tarchived\t"), "{text}");
    assert!(text.contains("unknown\tidle\t"), "{text}");
    let data = sessions_data("h-1", &all);
    assert_eq!(data["sessions"][1]["archived"], true);
}

#[test]
fn filter_sessions_by_state_selects_active_or_attention_rows() {
    let make = |id: &str, running: bool, needs_confirmation: bool| {
        let mut s: whalerein_core::api::SessionSummary =
            whalerein_proto::SessionSummary::default().into();
        s.session_id = id.into();
        s.running = running;
        s.needs_confirmation = needs_confirmation;
        s
    };
    let base = SessionList {
        sessions: vec![
            make("idle", false, false),
            make("running", true, false),
            make("confirm", false, true),
            make("both", true, true),
        ],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: vec![],
    };

    let mut active = base.clone();
    filter_sessions_by_state(&mut active, true, false);
    assert_eq!(
        active
            .sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        ["running", "confirm", "both"]
    );

    let mut attention = base.clone();
    filter_sessions_by_state(&mut attention, false, true);
    assert_eq!(
        attention
            .sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        ["confirm", "both"]
    );

    let mut unchanged = base;
    filter_sessions_by_state(&mut unchanged, false, false);
    assert_eq!(unchanged.sessions.len(), 4);
}

#[test]
fn session_rendering_keeps_ids_and_escapes_titles() {
    let mut session: whalerein_core::api::SessionSummary =
        whalerein_proto::SessionSummary::default().into();
    session.session_id = "child-2".into();
    session.parent_session_id = "root-1".into();
    session.title = "private\tfixture\u{1b}[31m".into();
    let list = SessionList {
        sessions: vec![session],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: vec![],
    };
    let text = render_sessions(&list, 2, None);
    assert!(
        text.contains("TITLE\tAGENT\tSTATUS\tUPDATED\tSESSION ID"),
        "{text}"
    );
    assert!(text.contains("child-2"), "{text}");
    assert!(text.contains("private\\tfixture"), "{text}");
    assert!(text.contains("Showing 1 of 2"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text}");
    assert_eq!(
        sessions_data("host", &list)["sessions"][0]["parent_session_id"],
        "root-1"
    );
}

#[test]
fn question_and_hostile_title_rendering_is_escaped_and_actionable() {
    let page = QuestionPageInfo {
        batches: vec![],
        next_cursor: String::new(),
        stamp: None,
        complete: true,
        encoded_bytes: 0,
    };
    let text = render_questions(&page, "host-1");
    assert!(text.contains("No pending questions"), "{text}");
    assert!(text.contains("whalerein session question list"));
    let mut page = page;
    page.next_cursor = "cursor-2".into();
    page.batches.push(whalerein_core::api::QuestionBatchInfo {
        session_id: "s-1".into(),
        batch_id: "b-1".into(),
        source_epoch: "epoch".into(),
        version: 2,
        digest: vec![0; 32],
        phase: "QUESTION_OPEN".into(),
        questions: vec![whalerein_core::api::QuestionItemInfo {
            id: "q-1".into(),
            question: "pick\tone\u{1b}[31m".into(),
            detail: None,
            header: None,
            options: vec![],
            multi_select: false,
            intent: None,
        }],
        answerable: true,
        content_unavailable: false,
    });
    let text = render_questions(&page, "host-1");
    assert!(text.contains("batch b-1 phase=QUESTION_OPEN"), "{text}");
    assert!(text.contains("pick\\tone"), "{text}");
    assert!(!text.contains('\u{1b}'));
    assert!(text.contains("--cursor cursor-2"));
    let list = SessionList {
        sessions: vec![],
        source: "dsh".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: vec![],
    };
    let text = render_sessions(&list, list.sessions.len(), None);
    assert!(text.contains("No matching sessions"));
    assert!(text.contains("session create"));
    assert!(!text.contains("[]"));
}

#[test]
fn tail_human_output_shows_state_transitions_once() {
    let mut renderer = TailRenderer::default();
    let mut state = whalerein_core::conversation::ViewUpdate::State(Default::default());
    if let whalerein_core::conversation::ViewUpdate::State(inner) = &mut state {
        inner.run_phase = whalerein_core::conversation::RunPhase::Running;
        inner.approvals.push(Default::default());
        inner.approvals[0].tool_name = "bash\u{1b}[0m".into();
    }
    let rendered = renderer.render(&state);
    assert!(rendered.contains("[state] running"), "{rendered}");
    assert!(
        rendered.contains("input-required: approval for bash"),
        "{rendered}"
    );
    assert!(!rendered.contains('\u{1b}'));
    assert_eq!(
        renderer.render(&state),
        "",
        "repeated state is not reprinted"
    );
    assert!(
        !is_tail_output(&state, false),
        "state alone does not satisfy --once"
    );
    let idle = whalerein_core::conversation::ViewUpdate::State(Default::default());
    let mut idle_mut = idle.clone();
    if let whalerein_core::conversation::ViewUpdate::State(inner) = &mut idle_mut {
        inner.run_phase = whalerein_core::conversation::RunPhase::Idle;
    }
    let rendered = renderer.render(&idle_mut);
    assert!(rendered.contains("[state] idle"), "{rendered}");
}

#[test]
fn json_envelopes_never_carry_terminal_control_sequences() {
    let error = CliOutcome::cli_failure("invalid_argument", "bad\tvalue", 2);
    let text = serde_json::to_string(&error.to_json()).unwrap();
    assert!(!text.contains('\u{1b}'));
    let mut outcome = CliOutcome::success(
        &Command::Hosts,
        serde_json::json!({"title": "\u{1b}[31mred"}),
        "",
    );
    outcome.human = sanitize_field("\u{1b}[31mred");
    assert!(!outcome.render().contains('\u{1b}'));
    assert!(!outcome.render().contains("[]"));
}

fn model_set_command() -> Command {
    Command::Model {
        action: ModelAction::Set {
            session: "session-1".into(),
            provider: "provider".into(),
            model: "model".into(),
            effort: None,
            instance: None,
            host: None,
        },
    }
}

#[test]
fn model_set_failures_explain_whether_a_retry_is_safe() {
    let outcome = core_error_outcome(
        &model_set_command(),
        whalerein_core::CoreError::InvalidInput("provider unavailable".into()),
    );
    assert_eq!(outcome.exit, 2);
    let message = outcome.error.unwrap().message;
    assert!(message.contains("no change was made"), "{message}");
    assert!(message.contains("retry only after"), "{message}");
    assert!(message.contains("whalerein session models"), "{message}");

    let outcome = core_error_outcome(
        &model_set_command(),
        whalerein_core::CoreError::Unavailable("provider offline".into()),
    );
    assert_eq!(outcome.exit, 5);
    let message = outcome.error.unwrap().message;
    assert!(
        message.contains("retry only after the provider recovers"),
        "{message}"
    );

    let outcome = core_error_outcome(
        &model_set_command(),
        whalerein_core::CoreError::UnknownResult,
    );
    assert_eq!(outcome.exit, 7);
    let message = outcome.error.unwrap().message;
    assert!(message.contains("do not resend"), "{message}");
    assert!(message.contains("model get"), "{message}");
}

#[test]
fn a_lost_question_pagination_state_points_at_a_fresh_listing() {
    let command = Command::Questions {
        session: "session-1".into(),
        cursor: "old".into(),
    };
    let outcome = core_error_outcome(
        &command,
        whalerein_core::CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::SnapshotRequired),
            message: "restart".into(),
        },
    );
    assert_eq!(outcome.exit, 8);
    let error = outcome.error.unwrap();
    assert_eq!(error.code, "snapshot_required");
    assert!(
        error.message.contains("without --cursor"),
        "{}",
        error.message
    );
}

/// The CLI string table must not drift from Core's own projection.
///
/// `core_error_outcome` uses `CoreError::action()` directly, but the CLI also
/// classifies error *code strings* for envelopes it builds itself
/// (`CliOutcome::local_failure`, lifecycle outcomes). Every Core-owned code the
/// CLI hard-codes therefore has to agree with the owning `CoreError::action()`;
/// otherwise the same `code` reports different guidance depending on which
/// layer produced the envelope. `cancelled` and `unknown` are excluded: the CLI
/// emits them for its own signal/interrupt outcomes (the same strings Core uses
/// for `Cancelled`/`UnknownResult`), and those envelopes carry CLI-level
/// recovery guidance pinned by the signal tests.
#[test]
fn every_core_local_code_keeps_the_core_action() {
    use whalerein_core::CoreError::*;

    for (error, code) in [
        (Config("fixture".into()), "invalid_configuration"),
        (
            RemovalReviewRequired("fixture".into()),
            "removal_review_required",
        ),
        (Timeout, "timeout"),
        (HostOffline, "host_offline"),
        (Unavailable("fixture".into()), "unavailable"),
        (Cache("fixture".into()), "cache_error"),
        (Security("fixture".into()), "security_error"),
        (Internal("fixture".into()), "internal"),
        (HostRejected, "rejected"),
        (Revoked, "revoked"),
        (AuthenticationRequired, "authentication_required"),
        (AuthorizationExpired, "authorization_expired"),
        (AuthorityClosed("fixture".into()), "authority_closed"),
        (NotPaired, "not_paired"),
        (
            FingerprintMismatch {
                expected: "aa".into(),
                actual: "bb".into(),
            },
            "host_fingerprint_mismatch",
        ),
        (DeviceQuotaExceeded, "device_quota_exceeded"),
        (TlsUntrusted, "tls_untrusted"),
        (LocalNetworkDenied, "local_network_denied"),
        (
            ServerMismatch {
                bound_origin: "https://access.test/".into(),
            },
            "server_mismatch",
        ),
        (InvitationExpired, "invitation_expired"),
        (InvitationInvalid, "invitation_invalid"),
        (InsecureDowngrade, "insecure_downgrade"),
    ] {
        assert_eq!(error.code(), code, "fixture code mismatch");
        assert_eq!(
            error_action(code),
            error.action(),
            "CLI action for {code} must match Core's projection"
        );
    }
}
