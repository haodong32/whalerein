use super::*;
use whalerein_core::api::{ConnectionState, LifecycleReceipt, OnlineStatus};

#[test]
fn unsupported_watch_points_to_history_on_the_same_host() {
    let command = Command::Tail {
        session: "session-1".into(),
        once: false,
        until_idle: false,
        timeout: None,
    };
    let target = SessionKey::new("host-1", "session-1").unwrap();
    let mut outcome = core_error_outcome(&command, whalerein_core::CoreError::Unsupported);
    outcome.set_session_target(&command, &target);
    let json = outcome.to_json();
    assert_eq!(json["error"]["code"], "unsupported_capability");
    assert_eq!(json["error"]["action"], "fix_input");
    assert!(outcome
        .render()
        .contains("session history session-1 --host host-1"));
    assert!(!outcome.render().contains("upgrade"));
    assert_eq!(outcome.exit, 9);
}

fn command() -> Command {
    Command::Hosts
}

fn handle() -> CommandHandle {
    CommandHandle {
        request_id: "r-1".into(),
        command_id: "c-1".into(),
        status: OnlineStatus::HostAccepted,
        model_selection: None,
        message_id: Some("m-1".into()),
        delivery_id: Some("d-1".into()),
        lifecycle_receipt: None,
        question_receipt: None,
    }
}

fn lifecycle_handle(disposition: &str) -> CommandHandle {
    let failed = matches!(disposition, "FAILED" | "UNKNOWN");
    CommandHandle {
        request_id: "r-1".into(),
        command_id: "c-1".into(),
        status: OnlineStatus::Succeeded,
        model_selection: None,
        message_id: None,
        delivery_id: None,
        lifecycle_receipt: Some(LifecycleReceipt {
            session_id: if failed {
                String::new()
            } else {
                "session-1".into()
            },
            parent_session_id: if failed { None } else { Some("parent".into()) },
            operation: "create".into(),
            disposition: disposition.into(),
            warning_code: (disposition == "READY_WITH_WARNING")
                .then(|| "workspace_attach_failed".into()),
            operation_id: Some("op-1".into()),
            phase: Some(if failed {
                "NATIVE".into()
            } else {
                "COMPLETE".into()
            }),
            reason_code: failed.then(|| {
                if disposition == "FAILED" {
                    "WORKSPACE_NOT_FOUND".into()
                } else {
                    "NATIVE_INTERNAL".into()
                }
            }),
            retryable: disposition == "FAILED",
            reconcile_mode: (disposition == "UNKNOWN").then(|| "OPERATION_ID".into()),
            reconcile_key: (disposition == "UNKNOWN").then(|| "op-1".into()),
            warning_detail: None,
            session: None,
        }),
        question_receipt: None,
    }
}

fn snapshot() -> DiagnosticsSnapshot {
    let text = serde_json::to_string_pretty(&json!({
        "schema": "whalerein/v1",
        "capture_id": "capture-1",
        "captured_at_unix_ms": 7,
        "report": {
            "schema": "whalerein/v1",
            "address": "https://access.test",
            "commands": {"non_terminal": 1, "unknown": 2},
        },
        "cache_warning": null,
    }))
    .unwrap();
    DiagnosticsSnapshot {
        schema: "whalerein/v1".into(),
        capture_id: "capture-1".into(),
        capture_time_unix_ms: 7,
        bytes: text.clone().into_bytes(),
        text,
        summary: "Diagnostic snapshot capture-1\nAddress: https://access.test\nCommands: 1 unfinished, 2 unknown\n".into(),
        redaction_fields: vec![],
        last_failure_code: None,
        last_failure_layer: None,
        last_failure_stage: None,
        core_version: "0.1.0".into(),
        protocol_version: None,
        address: None,
        fields: Vec::new(),
        hosts: vec![],
    }
}

#[test]
fn emits_stable_json_schema_for_successful_outcomes() {
    let outcome = CliOutcome::success(&command(), json!({"hosts": []}), "none\n");
    let value = outcome.to_json();
    assert_eq!(value["schema"], "whalerein/client/v1");
    assert_eq!(value["command"], "host.list");
    assert!(value.get("data").is_some());
    assert!(value.get("error").is_none());
}

#[test]
fn emits_stable_json_error_shape_for_failed_outcomes() {
    let outcome = CliOutcome::local_failure(&command(), "unauthorized", "no", 4);
    let value = outcome.to_json();
    assert_eq!(value["schema"], "whalerein/client/v1");
    assert_eq!(value["error"]["code"], "unauthorized");
    assert_eq!(value["error"]["message"], "no");
    assert_eq!(outcome.exit, 4);
    assert_eq!(outcome.render(), "error: no (unauthorized)\n");
}

#[test]
fn rendered_error_messages_sanitize_control_sequences() {
    let message = "bad\u{1b}[31mvalue\nnext";
    let outcome = CliOutcome::local_failure(&command(), "invalid_argument", message, 2);
    let rendered = outcome.render();
    assert!(
        !rendered.contains('\u{1b}'),
        "ANSI sequence leaked into rendered error: {rendered:?}"
    );
    assert!(
        rendered.contains("\\n"),
        "newline was not escaped: {rendered:?}"
    );
    assert!(rendered.ends_with("(invalid_argument)\n"), "{rendered:?}");
    assert_eq!(outcome.to_json()["error"]["message"], message);
}

#[test]
fn maps_core_error_to_cli_error_outcome() {
    let outcome = core_error_outcome(&command(), whalerein_core::CoreError::HostOffline);
    assert_eq!(outcome.command, "host.list");
    assert_eq!(outcome.error.unwrap().code, "host_offline");
    assert_eq!(outcome.exit, 5);
}

#[test]
fn unsupported_send_includes_a_runtime_compatibility_hint() {
    let command = Command::Send {
        session: "fixture".into(),
        image: Vec::new(),
        delivery: crate::cli::Delivery::EnqueueAfterRun,
        detach: false,
        timeout: None,
        operation_id: None,
        text: "synthetic".into(),
        stdin: false,
        file: None,
    };
    let outcome = core_error_outcome(&command, whalerein_core::CoreError::Unsupported);
    let error = outcome.error.unwrap();
    assert_eq!(error.code, "unsupported_capability");
    assert_eq!(outcome.exit, 9);
    assert!(error.message.contains("runtime compatibility"));
    assert!(!error.message.contains("synthetic"));
}

fn account_host(value: serde_json::Value) -> whalerein_core::api::AccountHost {
    serde_json::from_value(value).unwrap()
}

fn connection_snapshot(host_id: &str, state: ConnectionState) -> ConnectionSnapshot {
    ConnectionSnapshot {
        host_id: host_id.into(),
        state,
        code: None,
        since_unix_ms: 42,
    }
}

#[test]
fn cloud_hosts_render_one_row_with_counts_and_server_freshness() {
    let hosts = vec![account_host(json!({
        "hostId": "host-1",
        "displayName": "Studio",
        "online": true,
        "enrolled": true,
        "observation": "known",
        "enrollmentState": "enrollment_ready",
        "agentCount": 2,
        "connectedClients": 1,
        "summaryObservedAtUnixMs": 42,
        "summaryStale": true,
        "deviceAccess": "ready"
    }))];

    let human = render_account_hosts(&hosts);
    assert!(human.starts_with(CLOUD_HOST_HEADERS));
    assert!(human.contains("Studio\thost-1\tonline\tpaired\t2\t1"));
    assert!(human.contains("(stale)"));
    let data = account_hosts_data(&hosts);
    assert_eq!(data["hosts"][0]["agent_count"], 2);
    assert_eq!(data["hosts"][0]["connected_clients"], 1);
    assert_eq!(data["hosts"][0]["summary_observed_at_unix_ms"], 42);
    assert_eq!(data["hosts"][0]["summary_stale"], true);
    assert!(data["hosts"][0].get("connection").is_none());
    assert!(render_account_hosts(&[]).starts_with("No computers"));
}

#[test]
fn a_failed_refresh_reports_the_last_known_snapshot_and_probe_code() {
    let observation = (
        Some(connection_snapshot("host-1", ConnectionState::Connected)),
        Some("unavailable"),
    );
    assert_eq!(
        render_host_connection(&observation),
        "last known connected (unavailable)"
    );
    let data = host_connection_data(&observation);
    assert_eq!(data["state"], "connected");
    assert_eq!(data["code"], "unavailable");
    assert_eq!(data["observed"], "last_known");
    assert_eq!(data["since_unix_ms"], 42);
}

#[test]
fn renders_host_presence_and_session_summaries() {
    let hosts = vec![HostInfo {
        host_id: "h-1".into(),
        online: true,
        protocol_version: 1,
        fingerprint: "abcd".into(),
        ..HostInfo::default()
    }];
    let text = render_hosts(&hosts);
    assert!(text.contains("h-1"));
    assert!(text.contains("online"));
    assert!(render_hosts(&[]).contains("No authorized hosts"));
    let list = SessionList {
        sessions: vec![whalerein_core::api::SessionSummary {
            session_id: "s-1".into(),
            title: "title".into(),
            cwd: "/".into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: true,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: "cli".into(),
            history_cursor: String::new(),
            source_capabilities: None,
            instance_id: String::new(),
            queued_prompts: 0,
            archived: false,
            needs_confirmation: false,
        }],
        source: "dsh".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: vec![],
    };
    assert!(render_sessions(&list, list.sessions.len(), None).contains("s-1"));
    assert!(render_sessions(
        &SessionList {
            sessions: vec![],
            source: "cache".into(),
            complete: false,
            next_cursor: None,
            archived_count: 0,
            workspaces: vec![],
        },
        0,
        None
    )
    .contains("No matching sessions"));
    let data = sessions_data("h-1", &list);
    assert_eq!(data["host_id"], "h-1");
    assert_eq!(data["sessions"][0]["session_id"], "s-1");
}

#[test]
fn renders_model_selection_receipt_in_human_and_json_output() {
    let mut command = handle();
    command.model_selection = Some(whalerein_core::api::ModelSelectionReceipt {
        selected: Some(whalerein_core::api::ModelChoice {
            provider: "fixture-provider".into(),
            model: "fixture-model".into(),
            effort: Some("high".into()),
        }),
        effect_scope: "session_and_source_default_attempt".into(),
        default_persistence: "unconfirmed".into(),
    });
    let text = render_command(&command);
    for expected in [
        "provider: fixture-provider",
        "model: fixture-model",
        "effort: high",
        "effect: session_and_source_default_attempt",
        "default persistence: unconfirmed",
    ] {
        assert!(text.contains(expected));
    }
    let data = command_data(&command);
    assert_eq!(data["model_selection"]["selected"]["effort"], "high");
    assert_eq!(
        data["model_selection"]["default_persistence"],
        "unconfirmed"
    );
}

#[test]
fn renders_command_status_without_sensitive_payload() {
    let handle = handle();
    let text = render_command(&handle);
    assert!(text.contains("host_accepted"));
    assert!(text.contains("m-1"));
    assert!(text.contains("delivery: d-1"));
    let data = command_data(&handle);
    assert_eq!(data["delivery_id"], "d-1");
    assert_eq!(data["request_id"], "r-1");
    assert_eq!(data["status"], "host_accepted");
}

#[test]
fn renders_the_captured_snapshot_without_host_or_device_ids() {
    let text = render_snapshot(&snapshot());
    assert!(text.contains("Address: https://access.test"));
    assert!(text.contains("Commands: 1 unfinished, 2 unknown"));
    assert!(!text.contains("h-1"));
    assert!(!text.contains("Connection"));
    let data = snapshot_data(&snapshot());
    assert_eq!(data["commands"]["non_terminal"], 1);
    assert_eq!(data["capture_id"], "capture-1");
    assert_eq!(data["captured_at_unix_ms"], 7);
    assert!(data.get("connection").is_none());
}

#[test]
fn manifest_lists_fields_and_redactions() {
    let manifest = ExportManifest {
        schema: "whalerein/client/v1".into(),
        path: "out.json".into(),
        fields: vec!["address".into()],
        redactions: vec!["private keys".into()],
        bytes: 10,
        capture_id: "capture-1".into(),
        capture_time_unix_ms: 7,
    };
    let text = render_manifest(&manifest);
    assert!(text.contains("address"));
    assert!(text.contains("private keys"));
    assert_eq!(manifest_data(&manifest)["bytes"], 10);
}
#[test]
fn renders_every_lifecycle_disposition_without_claiming_unproven_identity() {
    let ready = render_lifecycle_outcome(&lifecycle_handle("READY")).unwrap();
    assert!(ready.contains("session-1"));
    assert!(ready.contains("is ready"));

    let warning = render_lifecycle_outcome(&lifecycle_handle("READY_WITH_WARNING")).unwrap();
    assert!(warning.contains("session-1"));
    assert!(warning.contains("workspace_attach_failed"));
    assert!(warning.contains("do not retry"));
    assert!(!warning.contains("Operation failed"));

    let failed = render_lifecycle_outcome(&lifecycle_handle("FAILED")).unwrap();
    assert!(failed.contains("failed before any native effect"));
    assert!(failed.contains("WORKSPACE_NOT_FOUND"));
    assert!(failed.contains("retryable: yes"));
    assert!(!failed.contains("session-1"));
    assert!(!render_command(&lifecycle_handle("FAILED")).contains("session:"));

    let unknown = render_lifecycle_outcome(&lifecycle_handle("UNKNOWN")).unwrap();
    assert!(unknown.contains("Outcome unknown"));
    assert!(unknown.contains("may have happened"));
    assert!(unknown.contains("operation id: op-1"));
    assert!(unknown.contains("reconcile: OPERATION_ID op-1"));
    assert!(unknown.contains("operation recover r-1"));
    assert!(!unknown.contains("was created"));
    assert!(!unknown.contains("not created"));
    assert!(!render_command(&lifecycle_handle("UNKNOWN")).contains("session:"));
}

#[test]
fn lifecycle_json_carries_all_four_states_and_machine_fields() {
    for disposition in ["READY", "READY_WITH_WARNING", "FAILED", "UNKNOWN"] {
        let outcome = CliOutcome::lifecycle(
            &command(),
            &lifecycle_handle(disposition),
            lifecycle_error_code(&lifecycle_handle(disposition)),
            "human\n".to_owned(),
            lifecycle_exit_code(&lifecycle_handle(disposition)),
        );
        let value = outcome.to_json();
        assert_eq!(
            value["data"]["lifecycle_receipt"]["disposition"],
            disposition
        );
        assert_eq!(value["data"]["lifecycle_receipt"]["operation"], "create");
        assert_eq!(value["data"]["lifecycle_receipt"]["operation_id"], "op-1");
        if disposition == "UNKNOWN" {
            assert_eq!(outcome.exit, 7);
            assert_eq!(value["error"]["code"], "unknown");
            assert_eq!(
                value["data"]["lifecycle_receipt"]["reconcile_mode"],
                "OPERATION_ID"
            );
        } else if disposition == "FAILED" {
            assert_eq!(outcome.exit, 3);
            assert_eq!(value["error"]["code"], "not_found");
            assert_eq!(
                value["data"]["lifecycle_receipt"]["reason_code"],
                "WORKSPACE_NOT_FOUND"
            );
        } else {
            assert_eq!(outcome.exit, 0);
            assert!(value.get("error").is_none());
        }
        assert_eq!(outcome.render(), "human\n");
    }
}
