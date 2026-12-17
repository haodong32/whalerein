use super::*;

#[test]
fn pairing_prompt_defaults_absent_preview_fields() {
    let prompt: PairingPrompt = serde_json::from_str(
            r#"{"host_id":"h","access_url":"https://access.test","fingerprint":"f","fingerprint_display":"F"}"#,
        )
        .unwrap();
    assert_eq!(prompt.display_name, "");
    assert_eq!(prompt.os_family, "");
    let with_preview: PairingPrompt = serde_json::from_value(serde_json::json!({
        "host_id": "h",
        "access_url": "https://access.test",
        "fingerprint": "f",
        "fingerprint_display": "F",
        "display_name": "Studio",
        "os_family": "macos",
    }))
    .unwrap();
    assert_eq!(with_preview.display_name, "Studio");
    assert_eq!(with_preview.os_family, "macos");
}

#[test]
fn online_status_names_are_stable() {
    assert_eq!(OnlineStatus::HostOffline.as_str(), "host_offline");
    assert!(OnlineStatus::Unknown.is_terminal());
    assert!(!OnlineStatus::HostAccepted.is_terminal());
    assert_eq!(
        OnlineStatus::from_proto(whalerein_proto::OnlineStatus::Succeeded as i32),
        Some(OnlineStatus::Succeeded)
    );
    assert_eq!(OnlineStatus::from_proto(0), None);
    assert_eq!(OnlineStatus::from_proto(999), None);
}

#[test]
fn preserves_session_summary_fields_through_proto_conversion() {
    let summary = SessionSummary {
        instance_id: String::new(),
        session_id: "s-1".into(),
        title: "title".into(),
        cwd: "/tmp".into(),
        created_at_unix_ms: 1,
        updated_at_unix_ms: 2,
        running: true,
        agent_available: true,
        blank: false,
        parent_session_id: String::new(),
        origin: "cli".into(),
        history_cursor: "source-head".into(),
        source_capabilities: None,
        queued_prompts: 2,
        archived: true,
        needs_confirmation: true,
    };
    let proto: whalerein_proto::SessionSummary = summary.clone().into();
    assert_eq!(SessionSummary::from(proto), summary);
}

#[test]
fn export_manifest_lists_fields_and_redactions() {
    let fields = ExportManifest::fields();
    assert_eq!(
        fields,
        vec![
            "schema".to_owned(),
            "core_version".to_owned(),
            "protocol_version".to_owned(),
            "capture_id".to_owned(),
            "captured_at_unix_ms".to_owned(),
            "report.address".to_owned(),
            "report.commands.non_terminal".to_owned(),
            "report.commands.unknown".to_owned(),
            "report.runtime.schema_version".to_owned(),
            "report.runtime.generated_at_unix_ms".to_owned(),
            "report.runtime.connected_clients".to_owned(),
            "report.runtime.started_at_unix_ms".to_owned(),
            "report.runtime.build.name".to_owned(),
            "report.runtime.build.version".to_owned(),
            "report.runtime.build.target".to_owned(),
            "report.runtime.build.profile".to_owned(),
            "report.runtime.build.git_commit".to_owned(),
            "report.runtime.cloud.state".to_owned(),
            "report.runtime.cloud.reconnects".to_owned(),
            "report.runtime.cloud.last_ready_unix_ms".to_owned(),
            "report.runtime.cloud.last_error".to_owned(),
            "report.runtime.sources".to_owned(),
            "report.runtime.channels".to_owned(),
            "report.runtime.watches".to_owned(),
            "report.runtime.recent_errors".to_owned(),
            "cache_warning".to_owned(),
            "hosts.label".to_owned(),
            "hosts.connection_state".to_owned(),
            "metrics".to_owned(),
            "last_failure.code".to_owned(),
            "last_failure.trace_id".to_owned(),
            "last_failure.recorded_at_unix_ms".to_owned(),
            "last_failure.events".to_owned(),
        ]
    );
    let redactions = ExportManifest::redactions();
    assert!(redactions.contains(&"private keys".into()));
    assert!(redactions.contains(&"full ciphertext".into()));
    assert!(redactions.contains(&"directory names and local host identities".into()));
}

#[test]
fn runtime_snapshot_redacts_build_fields_and_host_free_form_text() {
    let ws_user = "relay-user-9c1";
    let ws_secret = "relay-secret-7f3";
    let access_token = "access-token-4d2";
    let proxy_secret = "dXNlcjpwYXNz";
    let commit_secret = "commit-secret-8a4";
    let source_secret = "source-secret-1b6";
    let cloud_secret = "cloud-secret-5e0";
    let channel_secret = "channel-secret-2c9";
    let watch_secret = "watch-secret-6d7";
    let document = serde_json::json!({
        "schema_version": 2,
        "generated_at_unix_ms": 1,
        "started_at_unix_ms": 0,
        "build": {
            "name": format!("whalerein-hub accessToken={access_token}"),
            "version": "0.1.0",
            "target": format!("wss://{ws_user}:{ws_secret}@relay.example:443"),
            "profile": format!("debug Proxy-Authorization: Basic {proxy_secret}"),
            "git_commit": format!("clientSecret={commit_secret}")
        },
        "cloud": {
            "state": format!("ready password={cloud_secret}"),
            "authority": "cloud:workspace:region",
            "reconnects": 0
        },
        "sources": [{
            "product": "codex",
            "name": "Work",
            "state": format!("failed password={source_secret}")
        }],
        "channels": [{
            "id": "channel-1",
            "source": "host",
            "state": format!("open token={channel_secret}")
        }],
        "watches": [{
            "id": "watch-1",
            "channel": "channel-1",
            "source": "host",
            "state": format!("active password={watch_secret}")
        }],
        "recent_errors": [{
            "code": "adapter_attach_failed",
            "layer": "adapter",
            "trace_id": "0123456789abcdef",
            "message": "attach failed"
        }]
    });

    let snapshot = RuntimeSnapshot::from_wire_json(&document.to_string()).unwrap();
    for secret in [
        ws_user,
        ws_secret,
        access_token,
        commit_secret,
        source_secret,
        cloud_secret,
        channel_secret,
        watch_secret,
    ] {
        assert!(
            !serde_json::to_string(&snapshot).unwrap().contains(secret),
            "{secret} leaked from the snapshot"
        );
    }
    assert_eq!(snapshot.build.target, "wss://[REDACTED]@relay.example:443");
    assert!(snapshot.build.name.contains("[REDACTED]"));
    assert!(snapshot.build.profile.contains("[REDACTED]"));
    assert!(!serde_json::to_string(&snapshot)
        .unwrap()
        .contains(proxy_secret));
    assert_eq!(snapshot.sources[0].product, "codex");
    assert_eq!(snapshot.channels[0].id, "channel-1");
    assert_eq!(snapshot.watches[0].id, "watch-1");
    assert_eq!(snapshot.recent_errors[0].code, "adapter_attach_failed");

    let reencoded = serde_json::to_string(&snapshot).unwrap();
    let again = RuntimeSnapshot::from_wire_json(&reencoded).unwrap();
    assert_eq!(again, snapshot, "snapshot redaction is not idempotent");
}

#[test]
fn runtime_snapshot_rejects_unsupported_schema_versions() {
    let mut document: serde_json::Value =
        serde_json::from_str(&crate::api::test_support::default_runtime_snapshot_json()).unwrap();
    document["schema_version"] = serde_json::json!(RUNTIME_SNAPSHOT_SCHEMA_VERSION);
    assert!(RuntimeSnapshot::from_wire_json(&document.to_string()).is_ok());

    for version in [1_u64, 999] {
        document["schema_version"] = serde_json::json!(version);
        let error = RuntimeSnapshot::from_wire_json(&document.to_string())
            .expect_err("an unsupported schema version was accepted");
        assert!(
            error
                .to_string()
                .contains("unsupported runtime snapshot schema version"),
            "{error}"
        );
    }
}

#[test]
fn converts_proto_host_info_to_public_host_info() {
    let host: HostInfo = whalerein_proto::HostInfo {
        host_id: "h".into(),
        online: true,
        protocol_version: 1,
        fingerprint: "f".into(),
        ..Default::default()
    }
    .into();
    assert_eq!(host.host_id, "h");
}

#[test]
fn unknown_enums_never_project_as_the_zero_value() {
    let approval: ApprovalInfo = whalerein_proto::Approval {
        state: 99,
        decision: 98,
        ..Default::default()
    }
    .into();
    assert_eq!(approval.state, "UNKNOWN_ENUM_99");
    assert_eq!(approval.decision, "UNKNOWN_ENUM_98");

    let unspecified: ApprovalInfo = whalerein_proto::Approval::default().into();
    assert_eq!(unspecified.state, "APPROVAL_STATE_UNSPECIFIED");
    assert_eq!(unspecified.decision, "APPROVAL_DECISION_UNSPECIFIED");

    let batch: QuestionBatchInfo = whalerein_proto::QuestionBatch {
        phase: 99,
        ..Default::default()
    }
    .into();
    assert_eq!(batch.phase, "UNKNOWN_ENUM_99");

    let queue: PendingQueue = whalerein_proto::PendingQueue {
        items: vec![whalerein_proto::PendingQueueItem {
            placement: 97,
            ..Default::default()
        }],
        ..Default::default()
    }
    .into();
    assert_eq!(queue.items[0].placement, "UNKNOWN_ENUM_97");

    let catalog: ModelCatalog = whalerein_proto::ModelCatalog {
        failures: vec![whalerein_proto::ModelProviderFailure {
            id: "p".into(),
            name: "p".into(),
            code: 96,
        }],
        ..Default::default()
    }
    .into();
    assert_eq!(catalog.failures[0].code, "UNKNOWN_ENUM_96");
}

fn reviewed_approval(availability: whalerein_proto::ApprovalReviewAvailability) -> ApprovalInfo {
    whalerein_proto::Approval {
        instance_id: String::new(),
        approval_id: "approval-1".into(),
        session_id: "session-1".into(),
        tool_name: "bash".into(),
        call_id: "call-1".into(),
        reason: "fixture".into(),
        digest: vec![0xab; 32],
        version: 3,
        expires_at_unix_ms: 9,
        state: whalerein_proto::ApprovalState::Pending as i32,
        decision: whalerein_proto::ApprovalDecision::Unspecified as i32,
        review_action: "Change [REDACTED] credential scope".into(),
        review_target: "Sources/[REDACTED].swift".into(),
        review_impact: "Replaces the selected file content.".into(),
        review_availability: availability as i32,
    }
    .into()
}

#[test]
fn approval_review_projects_masked_facts_and_fails_closed() {
    use whalerein_proto::ApprovalReviewAvailability as Availability;

    let complete = reviewed_approval(Availability::ApprovalReviewComplete);
    assert_eq!(complete.review_action, "Change [REDACTED] credential scope");
    assert_eq!(complete.review_target, "Sources/[REDACTED].swift");
    assert_eq!(
        complete.review_impact,
        "Replaces the selected file content."
    );
    assert_eq!(complete.review_availability, "complete");

    assert_eq!(
        reviewed_approval(Availability::ApprovalReviewIncomplete).review_availability,
        "incomplete"
    );
    assert_eq!(
        reviewed_approval(Availability::ApprovalReviewUnavailable).review_availability,
        "unavailable"
    );
    // Unspecified and unknown values never claim completeness.
    assert_eq!(
        reviewed_approval(Availability::ApprovalReviewUnspecified).review_availability,
        "unavailable"
    );
    let unknown: ApprovalInfo = whalerein_proto::Approval {
        review_availability: 99,
        review_action: "Change [REDACTED] credential scope".into(),
        ..Default::default()
    }
    .into();
    assert_eq!(unknown.review_availability, "unavailable");
    assert_eq!(unknown.review_action, "Change [REDACTED] credential scope");

    // The default projection preserves empty facts instead of inventing
    // them from the tool name or reason.
    let absent: ApprovalInfo = whalerein_proto::Approval::default().into();
    assert!(absent.review_action.is_empty());
    assert!(absent.review_target.is_empty());
    assert!(absent.review_impact.is_empty());
    assert_eq!(absent.review_availability, "unavailable");
}

#[test]
fn approval_review_serde_defaults_keep_older_records_readable() {
    // An ApprovalInfo serialized before the review fields existed still
    // decodes, and a missing availability fails closed as `unavailable`.
    let old = r#"{
            "approval_id":"a",
            "session_id":"s",
            "tool_name":"bash",
            "call_id":"c",
            "reason":"why",
            "digest":"abab",
            "version":3,
            "expires_at_unix_ms":9,
            "state":"APPROVAL_STATE_PENDING",
            "decision":"APPROVAL_DECISION_UNSPECIFIED"
        }"#;
    let info: ApprovalInfo = serde_json::from_str(old).unwrap();
    assert!(info.review_action.is_empty());
    assert!(info.review_target.is_empty());
    assert!(info.review_impact.is_empty());
    assert_eq!(info.review_availability, "unavailable");

    let complete =
        reviewed_approval(whalerein_proto::ApprovalReviewAvailability::ApprovalReviewComplete);
    let value = serde_json::to_value(&complete).unwrap();
    assert_eq!(value["review_action"], "Change [REDACTED] credential scope");
    assert_eq!(value["review_target"], "Sources/[REDACTED].swift");
    assert_eq!(
        value["review_impact"],
        "Replaces the selected file content."
    );
    assert_eq!(value["review_availability"], "complete");
}

#[test]
fn capability_projection_keeps_every_flag_and_never_invents_a_delivery_mode() {
    let capabilities: SessionCapabilities = whalerein_proto::SourceCapabilities {
        history: true,
        resumable_history: true,
        live_text: true,
        interrupt: true,
        approvals: true,
        delivery_modes: vec![whalerein_proto::DeliveryMode::StartIfIdle as i32, 99],
        model_selection: true,
        pending_queue_read: true,
        pending_queue_edit: false,
        pending_queue_remove: false,
        pending_queue_steer: true,
        questions_read: true,
        questions_answer_open: false,
        questions_answer_continued: true,
        session_fork: true,
        ..Default::default()
    }
    .into();
    assert!(capabilities.history);
    assert!(capabilities.model_selection);
    assert!(capabilities.pending_queue_read);
    assert!(!capabilities.pending_queue_edit);
    assert!(capabilities.pending_queue_steer);
    assert!(capabilities.questions_read);
    assert!(!capabilities.questions_answer_open);
    assert!(capabilities.questions_answer_continued);
    assert!(capabilities.session_fork);
    // An unknown delivery mode is not advertised as a supported mode.
    assert_eq!(capabilities.delivery_modes, vec!["START_IF_IDLE"]);
    let back: whalerein_proto::SourceCapabilities = capabilities.into();
    assert_eq!(back.delivery_modes.len(), 1);
    assert!(!back.pending_queue_edit);
}

#[test]
fn shared_identifier_and_clock_contract_is_enforced_before_a_call() {
    use whalerein_proto::{validate_id, IdKind};
    assert!(validate_id(IdKind::Request, "req-1").is_ok());
    assert!(validate_id(IdKind::Request, "req|1").is_err());
    assert!(validate_id(IdKind::Session, "session/ü").is_ok());
    assert!(validate_id(IdKind::Command, "").is_ok());
    assert!(validate_id(IdKind::Request, "").is_err());
    assert!(validate_id(IdKind::Request, &"a".repeat(129)).is_err());

    let now = 1_000_000;
    assert!(whalerein_proto::validate_pairing_signature_time(now - 120_000, now).is_ok());
    assert!(whalerein_proto::validate_pairing_signature_time(now - 120_001, now).is_err());
    assert!(!whalerein_proto::is_expired(now + 1, now));
    assert!(whalerein_proto::is_expired(now, now));
}

#[test]
fn converts_proto_session_list_with_source_and_completeness() {
    let list = SessionList::from_proto(
        whalerein_proto::SessionList {
            next_cursor: None,
            sessions: vec![whalerein_proto::SessionSummary {
                session_id: "s".into(),
                ..Default::default()
            }],
            archived_count: 0,
            workspaces: Vec::new(),
        },
        "dsh",
        true,
    );
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.source, "dsh");
    assert!(list.complete);
    assert!(list.next_cursor.is_none());
}
