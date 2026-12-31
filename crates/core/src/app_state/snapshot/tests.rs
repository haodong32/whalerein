use super::*;
use crate::app_state::error::ErrorCode;

#[test]
fn session_identity_helpers_are_stable() {
    let session = SessionRef::new("host", "session");
    assert_eq!(session.scoped_id(), "host/session");
    assert_eq!(session.key().host_id, "host");
    assert_eq!(session.key().session_id, "session");
    assert_eq!(
        SessionRow {
            host_id: "host".into(),
            session_id: "session".into(),
            route_key: String::new(),
            host_label: "host".into(),
            title: String::new(),
            cwd: String::new(),
            created_at_unix_ms: 0,
            updated_at_unix_ms: 0,
            running: false,
            agent_available: false,
            blank: false,
            archived: false,
            queued_prompts: 0,
            instance_id: String::new(),
            agent_name: None,
            agent_origin: None,
            workspace_name: None,
            can_fork: false,
            status: SessionStatus::Idle,
            pinned: false,
            has_failed_send: false,
        }
        .scoped_id(),
        "host/session"
    );
}

#[test]
fn a_store_snapshot_reports_its_revision_and_scope() {
    let shell = ShellSnapshot {
        revision: 7,
        auth: AuthState::SignedIn,
        hosts: Vec::new(),
        active_host: None,
        loading: false,
        error: None,
        recovery: Vec::new(),
        ..ShellSnapshot::default()
    };
    let snapshot = StoreSnapshot::Shell(shell);
    assert_eq!(snapshot.revision(), 7);
    assert_eq!(snapshot.scope(), StoreScope::Shell);
    let all = StoreSnapshot::All(AllStoresSnapshot {
        shell: match snapshot.clone() {
            StoreSnapshot::Shell(shell) => shell,
            _ => unreachable!(),
        },
        session_list: SessionListSnapshot {
            revision: 0,
            host_id: String::new(),
            display_state: SessionListDisplayState::Loading,
            error: None,
            rows: Vec::new(),
            workspaces: Vec::new(),
            agents: Vec::new(),
            is_multi_agent: false,
            agent_filter: None,
            cwd_filter: None,
            showing_cached: false,
            complete: false,
            has_more: false,
            loading_more: false,
            query: String::new(),
            shows_archived: false,
            archived_count: 0,
            empty_reason: None,
            suggested_create_cwd: "/".into(),
            create_agent_id: None,
            create_cwd: Some("/".into()),
            create_cwd_explicit_default: false,
            agent_chips: Vec::new(),
            project_sections: Vec::new(),
            recent_workspaces: Vec::new(),
            connection_presentation: SessionConnectionPresentation::Connecting,
        },
        conversation: ConversationSnapshot {
            revision: 0,
            generation: 0,
            session: None,
            status: LoadStatus::Idle,
            error: None,
            availability: ConversationAvailability::Live,
            connection_presentation: SessionConnectionPresentation::Healthy { agent_count: None },
            agent_name: None,
            agent_origin: None,
            title: None,
            workspace_name: None,
            is_multi_agent: false,
            can_fork: false,
            running: false,
            working: false,
            timeline: Vec::new(),
            preview: LivePreview::default(),
            draft: None,
            draft_cursor_utf16: None,
            completion: None,
            draft_local_uploads: Vec::new(),
            remaining_image_slots: 0,
            draft_remote_refs: Vec::new(),
            draft_inline_tokens: Vec::new(),
            composer: ComposerCapabilities::default(),
            delivery: DeliverySelection::default(),
            queue: None,
            queue_status: LoadStatus::Idle,
            queue_error: None,
            approvals: Vec::new(),
            approvals_loaded: false,
            questions: AppQuestionsView::default(),
            command: AppCommandView::default(),
            quota: None,
            history: HistoryView::default(),
            watch: WatchView::default(),
            wait: WaitView::default(),
            activity: None,
            next_attention_session: None,
        },
        session_management: SessionManagementSnapshot::default(),
        attachments: AttachmentsSnapshot::default(),
        diagnostics: DiagnosticsSnapshot {
            revision: 0,
            loading: false,
            error: None,
            capture_id: None,
            captured_at_unix_ms: None,
            summary: None,
            last_failure_code: None,
            host_labels: Vec::new(),
            hosts: Vec::new(),
            redacted_fields: Vec::new(),
            structured: None,
            document_text: String::new(),
            document: Vec::new(),
            document_bytes: 0,
            export_path: None,
            exported_bytes: None,
        },
        remote_browser: RemoteBrowserSnapshot::default(),
    });
    assert_eq!(all.revision(), 0);
    assert_eq!(all.scope(), StoreScope::All);
}

#[test]
fn load_status_and_empty_helpers_agree() {
    assert!(LoadStatus::Ready.is_ready());
    assert!(!LoadStatus::Idle.is_ready());
    assert!(LoadStatus::Loading.is_loading());
    assert!(!LoadStatus::Ready.is_loading());
    assert!(LivePreview::default().is_empty());
    assert!(!LivePreview {
        attempt_id: None,
        blocks: vec![PreviewBlock {
            block_id: "b".into(),
            kind: PreviewKind::Text,
            text: "x".into(),
            incomplete: false,
        }],
        tools: Vec::new(),
        incomplete: false,
        active_tool_label: None,
    }
    .is_empty());
}

#[test]
fn approvals_are_actionable_only_while_pending() {
    let mut approval = ApprovalItem {
        approval_id: "a".into(),
        session_id: "s".into(),
        tool_name: "t".into(),
        call_id: "c".into(),
        reason: "r".into(),
        version: 1,
        expires_at_unix_ms: 0,
        state: "APPROVAL_STATE_PENDING".into(),
        decision: String::new(),
        instance_id: String::new(),
        review_action: String::new(),
        review_target: String::new(),
        review_impact: String::new(),
        review_availability: "complete".into(),
        actionable: true,
    };
    assert!(approval.is_actionable());
    approval.state = "APPROVAL_STATE_APPROVED".into();
    assert!(!approval.is_actionable());
}

#[test]
fn the_session_list_display_state_defaults_to_loading() {
    assert_eq!(
        SessionListDisplayState::default(),
        SessionListDisplayState::Loading
    );
}

#[test]
fn snapshot_json_keeps_the_store_tag_and_state() {
    let snapshot = StoreSnapshot::Shell(ShellSnapshot {
        revision: 2,
        auth: AuthState::Paired,
        hosts: Vec::new(),
        active_host: Some("host".into()),
        loading: false,
        error: None,
        recovery: vec![RecoverySignal::PendingCommands { count: 1 }],
        ..ShellSnapshot::default()
    });
    let value = serde_json::to_value(&snapshot).expect("json");
    assert_eq!(value["store"], "shell");
    assert_eq!(value["state"]["revision"], 2);
    assert_eq!(value["state"]["auth"], "paired");
}

#[test]
fn next_attention_session_serializes_only_when_present() {
    let mut snapshot = ConversationSnapshot::default();
    let value = serde_json::to_value(&snapshot).expect("json");
    assert!(
        value.get("next_attention_session").is_none(),
        "an absent projection must omit the field: {value}"
    );

    snapshot.next_attention_session = Some(AttentionSessionTarget {
        session: SessionRef::new("host", "session"),
        title: "Investigate flake".into(),
    });
    let value = serde_json::to_value(&snapshot).expect("json");
    assert_eq!(
        value["next_attention_session"],
        serde_json::json!({
            "session": {"host_id": "host", "session_id": "session"},
            "title": "Investigate flake",
        })
    );
}

#[test]
fn a_session_agent_keeps_its_legacy_string_and_typed_availability() {
    use crate::api::{SourceAvailability, SourceInstance};

    for (availability, wire, expected) in [
        (
            SourceAvailability::Unspecified,
            "unspecified",
            AgentAvailability::Unspecified,
        ),
        (
            SourceAvailability::Online,
            "online",
            AgentAvailability::Online,
        ),
        (
            SourceAvailability::Offline,
            "offline",
            AgentAvailability::Offline,
        ),
        (SourceAvailability::Stale, "stale", AgentAvailability::Stale),
    ] {
        let agent = AppSessionAgent::from(SourceInstance {
            agent_id: "agent".into(),
            product: "dsh".into(),
            name: "DSH".into(),
            profile: "default".into(),
            status: "online".into(),
            conflict: false,
            sessions: 0,
            clients: 0,
            last_seen_unix_ms: 0,
            current_instance_id: None,
            availability,
            capabilities: crate::api::SessionCapabilities::default(),
            checked: true,
            store_scope: "shared".into(),
        });
        assert_eq!(agent.availability, wire);
        assert_eq!(agent.availability_kind, expected);
    }
}
// ---------------------------------------------------------------------------
// Pairing failure vocabulary
// ---------------------------------------------------------------------------

/// Every typed pairing failure with its stable legacy token.
const PAIRING_FAILURES: &[(PairingFailure, &str)] = &[
    (PairingFailure::Empty, "invitation_empty"),
    (PairingFailure::Malformed, "invitation_malformed"),
    (
        PairingFailure::UnsupportedScheme,
        "invitation_unsupported_scheme",
    ),
    (
        PairingFailure::InvalidAccessUrl,
        "invitation_invalid_access_url",
    ),
    (PairingFailure::MissingToken, "invitation_missing_token"),
    (PairingFailure::Expired, "invitation_expired"),
    (PairingFailure::Timeout, "timeout"),
    (PairingFailure::Cancelled, "cancelled"),
    (
        PairingFailure::FingerprintMismatch,
        "host_fingerprint_mismatch",
    ),
    (PairingFailure::InvalidInput, "invalid_argument"),
    (PairingFailure::HostOffline, "host_offline"),
    (PairingFailure::Revoked, "revoked"),
    (
        PairingFailure::ProtocolVersionIncompatible,
        "protocol_version_incompatible",
    ),
    (PairingFailure::Conflict, "conflict"),
    (PairingFailure::Unavailable, "unavailable"),
    (PairingFailure::NotPaired, "not_paired"),
    (PairingFailure::Internal, "internal"),
];

#[test]
fn every_pairing_failure_round_trips_its_legacy_token() {
    for (failure, token) in PAIRING_FAILURES {
        assert_eq!(failure.as_str(), *token);
        assert_eq!(PairingFailure::from_wire(token), *failure);
    }
}

#[test]
fn pairing_failure_from_wire_keeps_the_legacy_ios_classification() {
    // The deleted iOS shell classified these exact wire tokens; a projection
    // produced by an older Core still renders identically.
    assert_eq!(
        PairingFailure::from_wire("host_fingerprint_mismatch"),
        PairingFailure::FingerprintMismatch
    );
    assert_eq!(
        PairingFailure::from_wire("security_error"),
        PairingFailure::FingerprintMismatch
    );
    assert_eq!(
        PairingFailure::from_wire("invalid_input"),
        PairingFailure::InvalidInput
    );
    assert_eq!(
        PairingFailure::from_wire("pairing_fenced"),
        PairingFailure::Cancelled
    );
    assert_eq!(
        PairingFailure::from_wire("pairing_committed_unconfirmed"),
        PairingFailure::Unavailable
    );
    assert_eq!(
        PairingFailure::from_wire("a-token-this-build-does-not-know"),
        PairingFailure::Internal
    );
    assert_eq!(PairingFailure::from_wire(""), PairingFailure::Internal);
}

#[test]
fn legacy_invitation_invalid_failure_is_classified_as_malformed() {
    // A live pairing attempt that the strict wire parser rejects publishes the
    // shared Core error token `invitation_invalid` alongside the typed
    // `Malformed` failure. Older projections only carried the legacy token, so
    // reading it must not degrade an invalid invitation to an internal error.
    assert_eq!(
        PairingFailure::from_wire("invitation_invalid"),
        PairingFailure::Malformed
    );
}

#[test]
fn pairing_failure_classifies_every_error_code() {
    // Total mapping: every `ErrorCode` variant must classify without a panic.
    let codes = [
        ErrorCode::InvalidInput,
        ErrorCode::NotFound,
        ErrorCode::Unauthorized,
        ErrorCode::AuthenticationRequired,
        ErrorCode::AuthorizationExpired,
        ErrorCode::Revoked,
        ErrorCode::QuotaExhausted,
        ErrorCode::DeviceQuotaExceeded,
        ErrorCode::RemovalReviewRequired,
        ErrorCode::HostOffline,
        ErrorCode::HostRejected,
        ErrorCode::Timeout,
        ErrorCode::UnknownResult,
        ErrorCode::Conflict,
        ErrorCode::Unsupported,
        ErrorCode::ProtocolIncompatible,
        ErrorCode::SelectionRequired,
        ErrorCode::InstanceUnavailable,
        ErrorCode::ApprovalDigestMismatch,
        ErrorCode::Cancelled,
        ErrorCode::NotPaired,
        ErrorCode::ChannelMismatch,
        ErrorCode::PayloadTooLarge,
        ErrorCode::RateLimited,
        ErrorCode::Unavailable,
        ErrorCode::Internal,
        ErrorCode::StaleCatalog,
        ErrorCode::NotOpen,
        ErrorCode::UnknownScenario,
        ErrorCode::TlsUntrusted,
        ErrorCode::LocalNetworkDenied,
        ErrorCode::ServerMismatch,
        ErrorCode::InvitationExpired,
        ErrorCode::InvitationInvalid,
        ErrorCode::InsecureDowngrade,
        ErrorCode::Other,
    ];
    for code in codes {
        // Every variant must produce a stable token and map back to a variant
        // that does not lose the token identity.
        let failure = PairingFailure::from_error_code(code);
        let token = failure.as_str();
        assert_eq!(
            PairingFailure::from_wire(token),
            failure,
            "ErrorCode::{code:?} classified as {failure:?} with token {token}"
        );
    }
    assert_eq!(
        PairingFailure::from_error_code(ErrorCode::InvitationExpired),
        PairingFailure::Expired
    );
    assert_eq!(
        PairingFailure::from_error_code(ErrorCode::Revoked),
        PairingFailure::Revoked
    );
    assert_eq!(
        PairingFailure::from_error_code(ErrorCode::ProtocolIncompatible),
        PairingFailure::ProtocolVersionIncompatible
    );
}

#[test]
fn pairing_outcome_serializes_the_typed_failure_additively() {
    let outcome = AppPairingOutcome {
        host_id: None,
        code: Some("invitation_empty".to_owned()),
        failure: Some(PairingFailure::Empty),
    };
    let value = serde_json::to_value(&outcome).expect("json");
    assert_eq!(value["code"], "invitation_empty");
    assert_eq!(value["failure"], "empty");

    // A projection from an older Core still deserializes: the typed field
    // defaults to `None` instead of failing the whole shell snapshot.
    let legacy: AppPairingOutcome =
        serde_json::from_value(serde_json::json!({"host_id": null, "code": "timeout"}))
            .expect("legacy outcome");
    assert_eq!(legacy.code.as_deref(), Some("timeout"));
    assert!(legacy.failure.is_none());
}
