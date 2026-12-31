//! Built-in deterministic scenario definitions for CLI and iOS.

use super::*;

pub(super) fn capabilities(_running: bool) -> SessionCapabilities {
    SessionCapabilities {
        history: true,
        resumable_history: true,
        live_text: true,
        interrupt: true,
        approvals: true,
        live_reasoning: true,
        tool_activity: true,
        conversation_notices: true,
        attachments: true,
        history_page: true,
        history_exact: true,
        send_followup: true,
        delivery_modes: vec![
            "START_IF_IDLE".to_owned(),
            "ENQUEUE_AFTER_RUN".to_owned(),
            "STEER".to_owned(),
        ],
        model_selection: true,
        model_catalog: true,
        model_read: true,
        pending_queue_read: true,
        pending_queue_edit: true,
        pending_queue_remove: true,
        pending_queue_steer: true,
        questions_read: true,
        questions_answer_open: true,
        questions_answer_continued: true,
        session_fork: true,
        session_create: true,
    }
}

pub(super) fn session(
    id: &str,
    title: &str,
    cwd: &str,
    updated: i64,
    running: bool,
) -> SessionSummary {
    SessionSummary {
        session_id: id.to_owned(),
        title: title.to_owned(),
        cwd: cwd.to_owned(),
        created_at_unix_ms: updated - 1_000,
        updated_at_unix_ms: updated,
        running,
        agent_available: true,
        blank: false,
        parent_session_id: String::new(),
        origin: "local".to_owned(),
        history_cursor: String::new(),
        source_capabilities: Some(capabilities(running)),
        queued_prompts: 0,
        archived: false,
        instance_id: "agent-1".to_owned(),
        needs_confirmation: false,
    }
}

pub(super) fn provider() -> ModelProvider {
    ModelProvider {
        id: "openai".to_owned(),
        name: "OpenAI".to_owned(),
        models: vec![
            ModelEntry {
                id: "gpt-5".to_owned(),
                name: "GPT-5".to_owned(),
                efforts: vec![
                    ModelEffort {
                        id: "low".to_owned(),
                        name: "Low".to_owned(),
                    },
                    ModelEffort {
                        id: "high".to_owned(),
                        name: "High".to_owned(),
                    },
                ],
                default_effort: "high".to_owned(),
            },
            ModelEntry {
                id: "gpt-5-mini".to_owned(),
                name: "GPT-5 mini".to_owned(),
                efforts: vec![ModelEffort {
                    id: "low".to_owned(),
                    name: "Low".to_owned(),
                }],
                default_effort: "low".to_owned(),
            },
        ],
    }
}

pub(super) fn catalog(failures: Vec<ModelProviderFailure>) -> ModelCatalog {
    ModelCatalog {
        default_selection: Some(ModelChoice {
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            effort: Some("high".to_owned()),
        }),
        groups: vec![provider()],
        failures,
        effect_scope: "session".to_owned(),
        complete: true,
    }
}

pub(super) fn session_model(next: Option<ModelChoice>, fallback: bool) -> SessionModel {
    SessionModel {
        pending: None,
        last_used: None,
        default_selection: Some(ModelChoice {
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            effort: Some("high".to_owned()),
        }),
        default_is_fallback: fallback,
        next,
        pending_known: true,
    }
}

pub(crate) fn text_message(
    id: &str,
    role: crate::conversation::MessageRole,
    text: &str,
    at: i64,
) -> ConversationMessage {
    ConversationMessage {
        message_id: id.to_owned(),
        role,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: format!("{id}-text"),
            content: Some(crate::conversation::content_block::Content::Text(
                crate::conversation::content_block::TextContent {
                    text: text.to_owned(),
                },
            )),
        }],
        authored_at_unix_ms: at,
        delivery_id: None,
    }
}

pub(super) fn empty_queue(session_id: &str) -> PendingQueue {
    PendingQueue {
        session_id: session_id.to_owned(),
        available: true,
        running: false,
        items: Vec::new(),
    }
}

pub(super) fn host() -> HostInfo {
    HostInfo {
        host_id: "host-local".to_owned(),
        display_name: "Local Host".to_owned(),
        agent_count: 1,
        connected_clients: 1,
        summary_observed_at_unix_ms: 0,
        summary_stale: false,
        online: true,
        protocol_version: whalerein_proto::PROTOCOL_VERSION,
        fingerprint: "fingerprint".to_owned(),
    }
}

pub(super) fn approval() -> ApprovalInfo {
    ApprovalInfo {
        approval_id: "approval-1".to_owned(),
        session_id: "session-idle".to_owned(),
        tool_name: "shell".to_owned(),
        call_id: "call-1".to_owned(),
        reason: "Run a command".to_owned(),
        digest: vec![7; 32],
        version: 3,
        expires_at_unix_ms: 9_999_999_999_999,
        state: "APPROVAL_STATE_PENDING".to_owned(),
        decision: "APPROVAL_DECISION_UNSPECIFIED".to_owned(),
        instance_id: "agent-1".to_owned(),
        review_action: "Run `ls`".to_owned(),
        review_target: "workspace".to_owned(),
        review_impact: "read-only".to_owned(),
        review_availability: "complete".to_owned(),
    }
}

pub(super) fn question_batch(session_id: &str) -> QuestionBatchInfo {
    QuestionBatchInfo {
        session_id: session_id.to_owned(),
        batch_id: "batch-1".to_owned(),
        source_epoch: "epoch".to_owned(),
        version: 1,
        digest: vec![9; 32],
        phase: "QUESTION_OPEN".to_owned(),
        questions: vec![crate::api::QuestionItemInfo {
            id: "q1".to_owned(),
            question: "Continue?".to_owned(),
            detail: None,
            header: Some("Confirm".to_owned()),
            options: vec![crate::api::QuestionOptionInfo {
                label: "Yes".to_owned(),
                description: None,
            }],
            multi_select: false,
            intent: None,
        }],
        answerable: true,
        content_unavailable: false,
    }
}

/// Every deterministic scenario this build ships.
pub fn scenario_summaries() -> Vec<ScenarioSummary> {
    vec![
        ScenarioSummary {
            id: "conversation.idle-ready",
            description: "Idle session with committed history, approvals and a question batch",
        },
        ScenarioSummary {
            id: "conversation.inline-images",
            description: "Committed history with inline images, a gallery and a tool attachment",
        },
        ScenarioSummary {
            id: "conversation.running-tools",
            description: "Running session with a live tool activity and steering enabled",
        },
        ScenarioSummary {
            id: "sessions.multi-workspace",
            description: "Two workspaces plus an archived session in the switcher",
        },
        ScenarioSummary {
            id: "sessions.windows-paths",
            description: "Windows Host workspace paths with a trailing separator",
        },
        ScenarioSummary {
            id: "management.model-picker",
            description: "Model catalog with efforts, a default fallback and one failed provider",
        },
        ScenarioSummary {
            id: "activity.running",
            description: "Running session with an active turn and committed history",
        },
        ScenarioSummary {
            id: "activity.awaiting-approval",
            description: "Session blocked on a pending tool approval",
        },
        ScenarioSummary {
            id: "activity.awaiting-question",
            description: "Session blocked on an answerable question batch",
        },
        ScenarioSummary {
            id: "activity.completed",
            description: "Session whose last turn completed and is now idle",
        },
        ScenarioSummary {
            id: "activity.failed",
            description: "Session whose last turn failed and is now idle",
        },
        ScenarioSummary {
            id: "activity.multi-session",
            description: "Two running sessions with the activity session focused",
        },
        ScenarioSummary {
            id: "picker.remote-browser-workspace",
            description: "Remote directory picker on the session workspace with one selection",
        },
        ScenarioSummary {
            id: "picker.remote-browser-offline",
            description: "Remote directory picker on a confirmed offline Host",
        },
        ScenarioSummary {
            id: "picker.remote-browser-truncated",
            description: "Remote directory picker whose listing hit the Host entry bound",
        },
        ScenarioSummary {
            id: "picker.completion-slash",
            description: "Composer `/` command and skill completion popup",
        },
        ScenarioSummary {
            id: "picker.completion-at",
            description: "Composer `@` remote workspace file completion popup",
        },
        ScenarioSummary {
            id: "picker.draft-mixed-attachments",
            description: "Composer draft with image, file and remote path attachments",
        },
    ]
}

/// Resolve one scenario id.
#[allow(clippy::type_complexity)]
pub fn scenario_by_id(id: &str) -> Option<Scenario> {
    if let Some(scenario) = picker_scenario(id) {
        return Some(scenario);
    }

    let (
        id,
        description,
        sessions,
        active,
        running,
        history,
        approvals,
        questions,
        failures,
        last_turn_phase,
    ): (
        &'static str,
        &'static str,
        Vec<SessionSummary>,
        Option<&str>,
        bool,
        Vec<ConversationMessage>,
        Vec<ApprovalInfo>,
        Vec<QuestionBatchInfo>,
        Vec<ModelProviderFailure>,
        Option<SessionActivityPhase>,
    ) = match id {
        "conversation.idle-ready" => (
            "conversation.idle-ready",
            "Idle session with committed history, approvals and a question batch",
            vec![
                session(
                    "session-idle",
                    "Release checklist",
                    "/work/whalerein",
                    1_700_000_200_000,
                    false,
                ),
                session(
                    "session-other",
                    "Investigate flake",
                    "/work/whalerein",
                    1_700_000_100_000,
                    false,
                ),
            ],
            Some("session-idle"),
            false,
            vec![
                text_message(
                    "m1",
                    crate::conversation::MessageRole::User,
                    "Summarise the release checklist",
                    1_700_000_000_000,
                ),
                text_message(
                    "m2",
                    crate::conversation::MessageRole::Assistant,
                    "Three items remain: docs, coverage and the iOS gate.",
                    1_700_000_001_000,
                ),
            ],
            vec![approval()],
            vec![question_batch("session-idle")],
            Vec::new(),
            None,
        ),
        "conversation.inline-images" => (
            "conversation.inline-images",
            "Committed history with inline images, a gallery and a tool attachment",
            vec![session(
                "session-inline-images",
                "Inline image gallery",
                "/work/whalerein",
                1_700_000_600_000,
                false,
            )],
            Some("session-inline-images"),
            false,
            vec![
                inline_image_message(
                    "m1",
                    crate::conversation::MessageRole::User,
                    "Here are the two failing screenshots.",
                    &["att-inline-1", "att-inline-2"],
                    1_700_000_000_000,
                ),
                inline_image_message(
                    "m2",
                    crate::conversation::MessageRole::Assistant,
                    "The single run capture is attached.",
                    &["att-inline-3"],
                    1_700_000_001_000,
                ),
                tool_attachment_message("m3", 1_700_000_002_000),
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ),
        "conversation.running-tools" => (
            "conversation.running-tools",
            "Running session with a live tool activity and steering enabled",
            vec![session(
                "session-running",
                "Migrate the transcript",
                "/work/whalerein",
                1_700_000_300_000,
                true,
            )],
            Some("session-running"),
            true,
            vec![
                text_message(
                    "m1",
                    crate::conversation::MessageRole::User,
                    "Read the transcript view",
                    1_700_000_000_000,
                ),
                text_message(
                    "m2",
                    crate::conversation::MessageRole::Assistant,
                    "Reading the file now.",
                    1_700_000_001_000,
                ),
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ),
        "sessions.multi-workspace" => {
            let mut archived = session(
                "session-archived",
                "Old experiment",
                "",
                1_700_000_050_000,
                false,
            );
            archived.archived = true;
            (
                "sessions.multi-workspace",
                "Two workspaces plus an archived session in the switcher",
                vec![
                    session(
                        "session-a",
                        "Alpha task",
                        "/work/alpha",
                        1_700_000_200_000,
                        false,
                    ),
                    session(
                        "session-b",
                        "Alpha follow-up",
                        "/work/alpha",
                        1_700_000_100_000,
                        false,
                    ),
                    session(
                        "session-c",
                        "Beta port",
                        "/work/beta",
                        1_700_000_150_000,
                        false,
                    ),
                    archived,
                ],
                None,
                false,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                None,
            )
        }
        "sessions.windows-paths" => (
            "sessions.windows-paths",
            "Windows Host workspace paths with a trailing separator",
            vec![
                session(
                    "session-win-a",
                    "Windows alpha",
                    r"C:\Users\me\project",
                    1_700_000_400_000,
                    false,
                ),
                session(
                    "session-win-b",
                    "Windows alpha follow-up",
                    r"C:\Users\me\project\",
                    1_700_000_300_000,
                    false,
                ),
                session(
                    "session-win-c",
                    "Windows beta",
                    r"C:\Users\me\other",
                    1_700_000_200_000,
                    false,
                ),
            ],
            None,
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ),
        "management.model-picker" => (
            "management.model-picker",
            "Model catalog with efforts, a default fallback and one failed provider",
            vec![session(
                "session-models",
                "Tune the model",
                "/work/whalerein",
                1_700_000_400_000,
                false,
            )],
            Some("session-models"),
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![ModelProviderFailure {
                id: "anthropic".to_owned(),
                name: "Anthropic".to_owned(),
                code: "unsupported_capability".to_owned(),
            }],
            None,
        ),
        "activity.running" => (
            "activity.running",
            "Running session with an active turn and committed history",
            vec![session(
                "session-activity",
                "Ship the activity projection",
                "/work/whalerein",
                1_700_000_600_000,
                true,
            )],
            Some("session-activity"),
            true,
            vec![
                text_message(
                    "m1",
                    crate::conversation::MessageRole::User,
                    "Ship the activity projection",
                    1_700_000_000_000,
                ),
                text_message(
                    "m2",
                    crate::conversation::MessageRole::Assistant,
                    "Working on it.",
                    1_700_000_001_000,
                ),
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ),
        "activity.awaiting-approval" => (
            "activity.awaiting-approval",
            "Session blocked on a pending tool approval",
            vec![session(
                "session-activity",
                "Ship the activity projection",
                "/work/whalerein",
                1_700_000_600_000,
                true,
            )],
            Some("session-activity"),
            true,
            vec![text_message(
                "m1",
                crate::conversation::MessageRole::User,
                "Ship the activity projection",
                1_700_000_000_000,
            )],
            // The shared approval fixture names the idle scenario's session;
            // this scenario's approval must belong to the focused session so
            // the projection and its approval describe the same work.
            vec![ApprovalInfo {
                session_id: "session-activity".to_owned(),
                ..approval()
            }],
            Vec::new(),
            Vec::new(),
            None,
        ),
        "activity.awaiting-question" => (
            "activity.awaiting-question",
            "Session blocked on an answerable question batch",
            vec![session(
                "session-activity",
                "Ship the activity projection",
                "/work/whalerein",
                1_700_000_600_000,
                true,
            )],
            Some("session-activity"),
            true,
            vec![text_message(
                "m1",
                crate::conversation::MessageRole::User,
                "Ship the activity projection",
                1_700_000_000_000,
            )],
            Vec::new(),
            vec![question_batch("session-activity")],
            Vec::new(),
            None,
        ),
        "activity.completed" => (
            "activity.completed",
            "Session whose last turn completed and is now idle",
            vec![session(
                "session-activity",
                "Ship the activity projection",
                "/work/whalerein",
                1_700_000_600_000,
                false,
            )],
            Some("session-activity"),
            false,
            vec![
                text_message(
                    "m1",
                    crate::conversation::MessageRole::User,
                    "Ship the activity projection",
                    1_700_000_000_000,
                ),
                text_message(
                    "m2",
                    crate::conversation::MessageRole::Assistant,
                    "Shipped.",
                    1_700_000_001_000,
                ),
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(SessionActivityPhase::Completed),
        ),
        "activity.failed" => (
            "activity.failed",
            "Session whose last turn failed and is now idle",
            vec![session(
                "session-activity",
                "Ship the activity projection",
                "/work/whalerein",
                1_700_000_600_000,
                false,
            )],
            Some("session-activity"),
            false,
            vec![
                text_message(
                    "m1",
                    crate::conversation::MessageRole::User,
                    "Ship the activity projection",
                    1_700_000_000_000,
                ),
                text_message(
                    "m2",
                    crate::conversation::MessageRole::Assistant,
                    "Stopped after an error.",
                    1_700_000_001_000,
                ),
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(SessionActivityPhase::Failed),
        ),
        "activity.multi-session" => (
            "activity.multi-session",
            "Two running sessions with the activity session focused",
            vec![
                session(
                    "session-activity",
                    "Ship the activity projection",
                    "/work/whalerein",
                    1_700_000_600_000,
                    true,
                ),
                session(
                    "session-activity-other",
                    "Background flake hunt",
                    "/work/whalerein",
                    1_700_000_500_000,
                    true,
                ),
            ],
            Some("session-activity"),
            true,
            vec![text_message(
                "m1",
                crate::conversation::MessageRole::User,
                "Ship the activity projection",
                1_700_000_000_000,
            )],
            Vec::new(),
            Vec::new(),
            Vec::new(),
            None,
        ),
        _ => return None,
    };
    let host_id = "host-local".to_owned();
    let capabilities = sessions
        .iter()
        .map(|session| (session.session_id.clone(), capabilities(session.running)))
        .collect();
    Some(Scenario {
        id,
        description,
        shell: ShellStatus {
            paired: true,
            signed_in: true,
            hosts: vec![host()],
            recovery: if running {
                vec![RecoverySignal::PendingCommands { count: 1 }]
            } else {
                Vec::new()
            },
            service: "whalerein_cloud".to_owned(),
            device_access: "ready".to_owned(),
            cloud: scenario_cloud(),
            ..ShellStatus::default()
        },
        capabilities,
        catalog: catalog(failures),
        session_model: session_model(None, true),
        history,
        queue: PendingQueue {
            running,
            ..empty_queue(active.unwrap_or_default())
        },
        approvals,
        questions,
        running,
        last_turn_phase,
        now_unix_ms: 1_700_000_500_000,
        diagnostics_summary: "Scenario capture: one Host, no retained failures.".to_owned(),
        host_id,
        sessions,
        active_session: active.map(str::to_owned),
        retained_operations: RetainedOperations::default(),
        attachment_descriptors: HashMap::new(),
        materialize_attachments: id == "conversation.inline-images",
        remote_fs: None,
        remote_browser: None,
        composer_commands: Vec::new(),
        completion: None,
        draft_text: None,
        draft_remote_refs: Vec::new(),
        draft_local_uploads: Vec::new(),
    })
}

/// Picker scenarios share one Host, one open session and the seeded remote
/// filesystem tree, then differ only in the projection they start from.
fn picker_scenario(id: &str) -> Option<Scenario> {
    let (id, description, seed) = match id {
        "picker.remote-browser-workspace" => (
            "picker.remote-browser-workspace",
            "Remote directory picker on the session workspace with one selection",
            PickerSeed::BrowserLoaded {
                truncated_total: None,
            },
        ),
        "picker.remote-browser-offline" => (
            "picker.remote-browser-offline",
            "Remote directory picker on a confirmed offline Host",
            PickerSeed::BrowserOffline,
        ),
        "picker.remote-browser-truncated" => (
            "picker.remote-browser-truncated",
            "Remote directory picker whose listing hit the Host entry bound",
            PickerSeed::BrowserLoaded {
                truncated_total: Some(250),
            },
        ),
        "picker.completion-slash" => (
            "picker.completion-slash",
            "Composer `/` command and skill completion popup",
            PickerSeed::CompletionSlash,
        ),
        "picker.completion-at" => (
            "picker.completion-at",
            "Composer `@` remote workspace file completion popup",
            PickerSeed::CompletionAt,
        ),
        "picker.draft-mixed-attachments" => (
            "picker.draft-mixed-attachments",
            "Composer draft with image, file and remote path attachments",
            PickerSeed::DraftMixed,
        ),
        _ => return None,
    };
    let workspace = "/Users/me/whalerein".to_owned();
    let session = session(
        "session-picker",
        "Picker fixture",
        &workspace,
        1_700_000_700_000,
        false,
    );
    let host_id = "host-local".to_owned();
    let mut shell = ShellStatus {
        paired: true,
        signed_in: true,
        hosts: vec![host()],
        service: "whalerein_cloud".to_owned(),
        device_access: "ready".to_owned(),
        cloud: scenario_cloud(),
        ..ShellStatus::default()
    };
    if matches!(seed, PickerSeed::BrowserOffline) {
        if let Some(host) = shell.hosts.first_mut() {
            host.online = false;
        }
        shell.connections = vec![crate::api::ConnectionSnapshot {
            host_id: host_id.clone(),
            state: crate::api::ConnectionState::Offline,
            code: None,
            since_unix_ms: 1_700_000_700_000,
        }];
    }
    let remote_fs = {
        let mut remote = RemoteFsScenario::workspace();
        if matches!(seed, PickerSeed::BrowserOffline) {
            remote.offline = true;
        }
        Some(remote)
    };
    let composer_commands = vec![
        ComposerCommandInfo {
            id: "command-compact".to_owned(),
            trigger_name: "/compact".to_owned(),
            description: "Compact the conversation context".to_owned(),
            kind: crate::api::ComposerCommandKind::Command,
            instant: true,
        },
        ComposerCommandInfo {
            id: "skill-review".to_owned(),
            trigger_name: "/review".to_owned(),
            description: "Review the working tree".to_owned(),
            kind: crate::api::ComposerCommandKind::Skill,
            instant: false,
        },
        ComposerCommandInfo {
            id: "skill-bug-patrol".to_owned(),
            trigger_name: "/bug-patrol".to_owned(),
            description: "Hunt for high-impact defects".to_owned(),
            kind: crate::api::ComposerCommandKind::Skill,
            instant: false,
        },
    ];
    let entries: Vec<AppRemoteBrowserEntry> = remote_fs
        .as_ref()
        .and_then(|remote| remote.directories.get(&workspace))
        .map(|page| {
            page.entries
                .iter()
                .map(|entry| AppRemoteBrowserEntry {
                    name: entry.name.clone(),
                    full_path: entry.full_path.clone(),
                    relative_path: entry.relative_path.clone(),
                    kind: match entry.kind {
                        crate::api::RemoteEntryKind::Directory => AppRemoteEntryKind::Directory,
                        crate::api::RemoteEntryKind::Image => AppRemoteEntryKind::Image,
                        crate::api::RemoteEntryKind::File => AppRemoteEntryKind::File,
                    },
                    is_hidden: entry.is_hidden,
                    size_bytes: entry.size_bytes,
                })
                .collect()
        })
        .unwrap_or_default();
    let (remote_browser, completion, draft_text, draft_remote_refs, draft_local_uploads) =
        match seed {
            PickerSeed::BrowserLoaded { truncated_total } => (
                Some(RemoteBrowserSnapshot {
                    revision: 1,
                    host_id: host_id.clone(),
                    host_name: "Studio Mac".to_owned(),
                    mode: AppRemoteBrowserMode::MultiSelectReference,
                    anchor: AppRemoteBrowserAnchor::Workspace,
                    current_path: workspace.clone(),
                    home_path: Some("/Users/me".to_owned()),
                    workspace_path: Some(workspace.clone()),
                    breadcrumbs: Vec::new(),
                    recent_paths: vec![workspace.clone()],
                    load_state: AppRemoteBrowserLoadState::Loaded { truncated_total },
                    entries,
                    selected_paths: vec![format!("{workspace}/README.md")],
                    search_query: String::new(),
                    filter: AppRemoteBrowserFilter::All,
                    can_create_folder: true,
                    has_more: truncated_total.is_some(),
                    loading_more: false,
                    refreshing: false,
                    load_more_error: None,
                }),
                None,
                None,
                Vec::new(),
                Vec::new(),
            ),
            PickerSeed::BrowserOffline => (
                Some(RemoteBrowserSnapshot {
                    revision: 1,
                    host_id: host_id.clone(),
                    host_name: "Studio Mac".to_owned(),
                    mode: AppRemoteBrowserMode::SingleDirectory,
                    anchor: AppRemoteBrowserAnchor::Workspace,
                    current_path: workspace.clone(),
                    home_path: None,
                    workspace_path: Some(workspace.clone()),
                    breadcrumbs: Vec::new(),
                    recent_paths: Vec::new(),
                    load_state: AppRemoteBrowserLoadState::Offline {
                        message: "host_offline".to_owned(),
                    },
                    entries: Vec::new(),
                    selected_paths: Vec::new(),
                    search_query: String::new(),
                    filter: AppRemoteBrowserFilter::All,
                    can_create_folder: false,
                    has_more: false,
                    loading_more: false,
                    refreshing: false,
                    load_more_error: None,
                }),
                None,
                None,
                Vec::new(),
                Vec::new(),
            ),
            PickerSeed::CompletionSlash => (
                None,
                Some(CompletionSeed {
                    text: "/re".to_owned(),
                    cursor_utf16: 3,
                    status: AppCompletionStatus::Ready,
                    can_browse: true,
                    items: Vec::new(),
                }),
                Some("/re".to_owned()),
                Vec::new(),
                Vec::new(),
            ),
            PickerSeed::CompletionAt => {
                let items = remote_fs
                    .as_ref()
                    .and_then(|remote| remote.searches.get("read"))
                    .map(|page| {
                        page.entries
                            .iter()
                            .map(|entry| AppCompletionItem {
                                id: entry.full_path.clone(),
                                title: entry.name.clone(),
                                subtitle: entry.relative_path.clone(),
                                trigger_name: String::new(),
                                kind: AppCompletionItemKind::RemoteFile,
                                instant: false,
                                path: Some(entry.full_path.clone()),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let text = "please review @read".to_owned();
                (
                    None,
                    Some(CompletionSeed {
                        cursor_utf16: text.chars().map(char::len_utf16).sum::<usize>() as u32,
                        text: text.clone(),
                        status: AppCompletionStatus::Ready,
                        can_browse: true,
                        items,
                    }),
                    Some(text),
                    Vec::new(),
                    Vec::new(),
                )
            }
            PickerSeed::DraftMixed => {
                let image = AppDraftLocalUpload {
                    id: "upload-1".to_owned(),
                    name: "photo.png".to_owned(),
                    media_type: "image/png".to_owned(),
                    size_bytes: 1_048_576,
                    kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
                    staging_path: "/tmp/whalerein-staging/photo.png".to_owned(),
                    thumbnail_path: None,
                    upload_state: AppDraftUploadState::Staged,
                    error: None,
                };
                let file = AppDraftLocalUpload {
                    id: "upload-2".to_owned(),
                    name: "server.log".to_owned(),
                    media_type: "text/plain".to_owned(),
                    size_bytes: 2_097_152,
                    kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
                    staging_path: "/tmp/whalerein-staging/server.log".to_owned(),
                    thumbnail_path: None,
                    upload_state: AppDraftUploadState::Staged,
                    error: None,
                };
                let remote = AppDraftRemoteRef {
                    id: "remote-ref-1".to_owned(),
                    host_name: "Studio Mac".to_owned(),
                    display_path: "README.md".to_owned(),
                    full_path: format!("{workspace}/README.md"),
                    kind: AppRemoteEntryKind::File,
                };
                (
                    None,
                    None,
                    Some("/review Please check the attached logs".to_owned()),
                    vec![remote],
                    vec![image, file],
                )
            }
        };
    Some(Scenario {
        id,
        description,
        shell,
        host_id: host_id.clone(),
        sessions: vec![session.clone()],
        capabilities: HashMap::from([(session.session_id.clone(), capabilities(session.running))]),
        catalog: catalog(Vec::new()),
        session_model: session_model(None, true),
        history: Vec::new(),
        queue: empty_queue(&session.session_id),
        approvals: Vec::new(),
        questions: Vec::new(),
        active_session: Some(session.session_id.clone()),
        running: false,
        last_turn_phase: None,
        now_unix_ms: 1_700_000_700_000,
        diagnostics_summary: "Picker scenario: one Host, no retained failures.".to_owned(),
        retained_operations: RetainedOperations::default(),
        attachment_descriptors: HashMap::new(),
        materialize_attachments: false,
        remote_fs,
        remote_browser,
        composer_commands,
        completion,
        draft_text,
        draft_remote_refs,
        draft_local_uploads,
    })
}

/// Which picker projection one scenario starts from.
#[derive(Clone, Copy)]
enum PickerSeed {
    BrowserLoaded { truncated_total: Option<u32> },
    BrowserOffline,
    CompletionSlash,
    CompletionAt,
    DraftMixed,
}

pub(crate) fn scenario_cloud_account() -> CloudAccountProfile {
    CloudAccountProfile {
        account_id: "account-scenario".to_owned(),
        email: "operator@whalerein.test".to_owned(),
        issuer: "https://login.whalerein.com/oidc".to_owned(),
        subject: "subject-scenario".to_owned(),
        workspace_id: "workspace-scenario".to_owned(),
    }
}

pub(super) fn scenario_cloud_directory() -> Vec<CloudDirectoryHostEntry> {
    vec![CloudDirectoryHostEntry {
        host_id: "host-local".to_owned(),
        display_name: "Local Host".to_owned(),
        agent_count: 1,
        connected_clients: 1,
        summary_observed_at_unix_ms: 1_700_000_500_000,
        summary_stale: false,
        enrolled: true,
        online: true,
        presence: "online".to_owned(),
        observation: "observed".to_owned(),
        enrollment_state: "enrolled".to_owned(),
        pairing_eligible: false,
        device_access: "granted".to_owned(),
        // Projected by `CloudStore::snapshot` from the fields above.
        access: CloudHostAccess::default(),
        // The scenario Host is online, so it is not removable.
        display_state: crate::app_state::snapshot::CloudHostDisplayState::Online,
        displayed_online: true,
        can_remove: false,
    }]
}

pub(super) fn scenario_cloud() -> CloudSnapshot {
    CloudSnapshot {
        account: Some(scenario_cloud_account()),
        current_session_id: Some("session-scenario".to_owned()),
        directory: scenario_cloud_directory(),
        // Deterministic scenario data is an authoritative, completed directory
        // read, so a seeded shell may act on its Hosts.
        directory_fresh: true,
        ..CloudSnapshot::default()
    }
}

/// Default prompt a scenario pairing attempt confirms for `host_id`.
pub(crate) fn scenario_pairing_prompt(host_id: &str) -> crate::api::PairingPrompt {
    let fingerprint = "ab".repeat(32);
    crate::api::PairingPrompt {
        host_id: host_id.to_owned(),
        access_url: "https://access.whalerein.test".to_owned(),
        fingerprint_display: crate::util::format_fingerprint(&fingerprint),
        fingerprint,
        display_name: "Studio Mac".to_owned(),
        os_family: "macOS".to_owned(),
    }
}

pub(super) fn core_approval(approval: &ApprovalInfo) -> Approval {
    Approval {
        approval_id: approval.approval_id.clone(),
        session_id: approval.session_id.clone(),
        tool_name: approval.tool_name.clone(),
        call_id: approval.call_id.clone(),
        reason: approval.reason.clone(),
        digest: approval.digest.clone(),
        version: approval.version,
        expires_at_unix_ms: approval.expires_at_unix_ms,
        state: ApprovalState::from_str_name(&approval.state).unwrap_or(ApprovalState::Unspecified),
        decision: ApprovalDecision::from_str_name(&approval.decision)
            .unwrap_or(ApprovalDecision::Unspecified),
        instance_id: approval.instance_id.clone(),
        review_action: approval.review_action.clone(),
        review_target: approval.review_target.clone(),
        review_impact: approval.review_impact.clone(),
        review_availability: approval.review_availability.clone(),
    }
}

pub(super) fn event_payload(session: &SessionKey, payload: SessionEventPayload) -> SessionEvent {
    SessionEvent {
        session: session.clone(),
        observation_id: SCENARIO_OBSERVATION.to_owned(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload,
    }
}

/// One message whose blocks are an intro text plus image attachments.
pub(crate) fn inline_image_message(
    id: &str,
    role: crate::conversation::MessageRole,
    text: &str,
    references: &[&str],
    at: i64,
) -> ConversationMessage {
    let mut blocks = vec![crate::conversation::ContentBlock {
        block_id: format!("{id}-text"),
        content: Some(crate::conversation::content_block::Content::Text(
            crate::conversation::content_block::TextContent {
                text: text.to_owned(),
            },
        )),
    }];
    for (index, reference) in references.iter().enumerate() {
        blocks.push(scenario_image_block(index, reference));
    }
    ConversationMessage {
        message_id: id.to_owned(),
        role,
        blocks,
        authored_at_unix_ms: at,
        delivery_id: None,
    }
}

/// One deterministic image attachment block shared by the Debug UI fixture.
pub(crate) fn scenario_image_block(
    index: usize,
    reference: &str,
) -> crate::conversation::ContentBlock {
    crate::conversation::ContentBlock {
        block_id: format!("attachment-{index}"),
        content: Some(crate::conversation::content_block::Content::Attachment(
            crate::conversation::content_block::AttachmentContent {
                media_type: "image/png".to_owned(),
                name: format!("run-{index}.png"),
                size: 81,
                available: true,
                attachment_ref: (*reference).to_owned(),
                cache_key: format!("cache-{reference}"),
                width: 8,
                height: 8,
            },
        )),
    }
}

/// One tool result that carries an image attachment, for the folded tool strip.
pub(crate) fn tool_attachment_message(id: &str, at: i64) -> ConversationMessage {
    use crate::conversation::{
        content_block, MessageRole, ToolActivity, ToolActivityId, ToolOutcome, ToolResultPart,
        ToolStage, ToolState,
    };
    ConversationMessage {
        message_id: id.to_owned(),
        role: MessageRole::Tool,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: "tool-1".to_owned(),
            content: Some(content_block::Content::ToolActivity(ToolActivity {
                id: ToolActivityId {
                    call_id: "call-inline".to_owned(),
                },
                name: "read_image".to_owned(),
                summary: Some("read run capture".to_owned()),
                order: 1,
                state: ToolState::Succeeded,
                stages: vec![ToolStage::Settlement],
                progress: None,
                failure_code: None,
                result: vec![ToolResultPart::Attachment(
                    content_block::AttachmentContent {
                        media_type: "image/png".to_owned(),
                        name: "tool-run.png".to_owned(),
                        size: 81,
                        available: true,
                        attachment_ref: "att-inline-tool".to_owned(),
                        cache_key: "cache-att-inline-tool".to_owned(),
                        width: 8,
                        height: 8,
                    },
                )],
                outcome: ToolOutcome::Succeeded,
                attempt: None,
                call_missing: false,
                questions: Vec::new(),
            })),
        }],
        authored_at_unix_ms: at,
        delivery_id: None,
    }
}

/// Deterministic 8x8 PNG written by the Debug inline-image fixture only.
pub(crate) fn scenario_png_bytes() -> &'static [u8] {
    &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 8, 0, 0, 0, 8, 8, 2,
        0, 0, 0, 75, 109, 41, 220, 0, 0, 0, 24, 73, 68, 65, 84, 120, 156, 99, 112, 56, 114, 4, 43,
        98, 160, 135, 68, 92, 204, 51, 172, 136, 116, 9, 0, 221, 77, 110, 65, 215, 54, 148, 125, 0,
        0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ]
}
