use super::*;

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
        },
        conversation: ConversationSnapshot {
            revision: 0,
            generation: 0,
            session: None,
            status: LoadStatus::Idle,
            error: None,
            availability: ConversationAvailability::Live,
            agent_name: None,
            agent_origin: None,
            running: false,
            working: false,
            timeline: Vec::new(),
            preview: LivePreview::default(),
            draft: None,
            composer: ComposerCapabilities::default(),
            delivery: DeliverySelection::default(),
            queue: None,
            queue_status: LoadStatus::Idle,
            queue_error: None,
            approvals: Vec::new(),
            questions: AppQuestionsView::default(),
            command: AppCommandView::default(),
            quota: None,
            history: HistoryView::default(),
            watch: WatchView::default(),
            wait: WaitView::default(),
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
            document_text: String::new(),
            document: Vec::new(),
            document_bytes: 0,
            export_path: None,
            exported_bytes: None,
        },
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
