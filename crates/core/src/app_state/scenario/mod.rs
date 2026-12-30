//! Deterministic scenario driver.
//!
//! One Rust scenario source replaces the per-platform fixture trees. iOS
//! Debug, previews, UI tests and the headless CLI all read the same ids through
//! [`AppController::for_scenario`].

use std::collections::HashMap;
use std::sync::{Mutex, Weak};

use crate::api::{
    ApprovalInfo, Cancellation, CommandHandle, ConnectionSnapshot, CoreError, CoreResult,
    CreateSessionInput, DeliveryMode, DiagnosticsHost, DiagnosticsSnapshot, DownloadOutcome,
    DownloadProgress, ExportManifest, ForkOutcome, HistoryContinuity, HistorySnapshot, HostInfo,
    LifecycleReceipt, ModelCatalog, ModelChoice, ModelEffort, ModelEntry, ModelProvider,
    ModelProviderFailure, ModelSelectionReceipt, ObservationInterests, OnlineStatus, PendingQueue,
    PendingQueueAction, QuestionAnswer, QuestionBatchInfo, QuestionStamp, QuestionView,
    SessionCapabilities, SessionEvent, SessionEventPayload, SessionKey, SessionList,
    SessionListRequest, SessionModel, SessionSummary, SourceAvailability, SourceInstance,
};
use crate::conversation::{
    Approval, ApprovalDecision, ApprovalState, AttemptRef, ConversationMessage, MessageRole,
    RunPhase, SessionState, ViewUpdate,
};
use crate::history::{HistoryContinuation, HistoryPage, HistoryPageRequest, HistorySource};
use tokio::sync::mpsc;

use crate::app_state::backend::{
    AttachmentDescriptor, AttachmentRequest, BoxFuture, ComposerCommandInfo, CoreBackend,
    DirectoryPage, HostMonitorSubscription, LiveActivityRegistrationRequest,
    PushRegistrationRequest, RemoteDirEntry, RemoteFsCapabilities, RetainedOperation,
    RetainedOperations, SendAttachments, SendFollowResult, SessionSubscription, ShellStatus,
    WorkspaceSearchPage,
};
use crate::app_state::controller::{AppController, FixedClock};
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::snapshot::{
    AppCompletionItem, AppCompletionItemKind, AppCompletionStatus, AppDraftLocalUpload,
    AppDraftRemoteRef, AppDraftUploadState, AppRemoteBrowserAnchor, AppRemoteBrowserEntry,
    AppRemoteBrowserFilter, AppRemoteBrowserLoadState, AppRemoteBrowserMode, AppRemoteEntryKind,
    CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo, CloudConnectOutcome,
    CloudDirectoryHostEntry, CloudHostAccess, CloudSnapshot, PushLiveActivityView,
    PushRegistrationView, PushSnapshot, RecoverySignal, RemoteBrowserSnapshot,
    SessionActivityPhase, SessionRef,
};

use std::sync::Arc;

const SCENARIO_OBSERVATION: &str = "scenario-observation";

/// One deterministic journey fixture.
mod backend;
mod catalog;
#[cfg(test)]
mod tests;

pub use backend::{scenario_attempt, ScenarioBackend, ScenarioBehavior};
pub use catalog::{scenario_by_id, scenario_summaries};
pub(crate) use catalog::{scenario_cloud_account, scenario_pairing_prompt};

#[derive(Clone)]
pub struct Scenario {
    pub id: &'static str,
    pub description: &'static str,
    pub shell: ShellStatus,
    pub host_id: String,
    pub sessions: Vec<SessionSummary>,
    pub capabilities: HashMap<String, SessionCapabilities>,
    pub catalog: ModelCatalog,
    pub session_model: SessionModel,
    pub history: Vec<ConversationMessage>,
    pub queue: PendingQueue,
    pub approvals: Vec<ApprovalInfo>,
    pub questions: Vec<QuestionBatchInfo>,
    pub active_session: Option<String>,
    pub running: bool,
    /// Terminal phase of the seeded last turn, when the fixture models a
    /// session whose most recent turn already finished.
    pub last_turn_phase: Option<SessionActivityPhase>,
    pub now_unix_ms: i64,
    pub diagnostics_summary: String,
    /// Retained send and pending control/pairing operations seeded by a
    /// fixture. Production scenarios start with an empty journal.
    pub retained_operations: RetainedOperations,
    /// Display metadata for attachment references outside the loaded window.
    pub attachment_descriptors: HashMap<String, AttachmentDescriptor>,
    /// Write deterministic PNG bytes for attachment downloads.
    ///
    /// Only the Debug UI fixture sets this: it lets an XCUITest exercise the
    /// real inline-image -> lightbox path without a Host. Production scenarios
    /// never materialize bytes.
    pub materialize_attachments: bool,
    /// Seeded remote filesystem policy for the picker scenarios.
    pub remote_fs: Option<RemoteFsScenario>,
    /// Seeded remote browser projection (already-loaded page, offline, ...).
    pub remote_browser: Option<RemoteBrowserSnapshot>,
    /// Seeded `/` catalog.
    pub composer_commands: Vec<ComposerCommandInfo>,
    /// Seeded completion popup for the completion scenarios.
    pub completion: Option<CompletionSeed>,
    /// Seeded composer draft attachment payload.
    pub draft_text: Option<String>,
    pub draft_remote_refs: Vec<AppDraftRemoteRef>,
    pub draft_local_uploads: Vec<AppDraftLocalUpload>,
    pub draft_active_skill: Option<String>,
}

/// Seeded remote filesystem policy for deterministic picker scenarios.
#[derive(Clone, Default)]
pub struct RemoteFsScenario {
    pub capabilities: RemoteFsCapabilities,
    /// Directory pages keyed by requested path (`""` resolves to `$HOME`).
    pub directories: HashMap<String, DirectoryPage>,
    /// Search pages keyed by query.
    pub searches: HashMap<String, WorkspaceSearchPage>,
    /// Report a confirmed offline Host.
    pub offline: bool,
    /// Paths that fail with a permission error.
    pub permission_denied: Vec<String>,
}

impl RemoteFsScenario {
    /// Standard macOS-like picker tree used by the workspace scenario.
    pub fn workspace() -> Self {
        let home = "/Users/me".to_owned();
        let workspace = "/Users/me/whalerein".to_owned();
        let directories = HashMap::from([
            (
                String::new(),
                DirectoryPage {
                    canonical_path: home.clone(),
                    home_path: home.clone(),
                    parent_path: None,
                    entries: vec![
                        dir_entry("whalerein", &workspace, "whalerein"),
                        dir_entry("Documents", "/Users/me/Documents", "Documents"),
                        file_entry("notes.md", "/Users/me/notes.md", "notes.md", 1_024),
                    ],
                    total_count: 3,
                    truncated: false,
                    next_cursor: None,
                },
            ),
            (
                home.clone(),
                DirectoryPage {
                    canonical_path: home.clone(),
                    home_path: home.clone(),
                    parent_path: None,
                    entries: vec![
                        dir_entry("whalerein", &workspace, "whalerein"),
                        dir_entry("Documents", "/Users/me/Documents", "Documents"),
                        file_entry("notes.md", "/Users/me/notes.md", "notes.md", 1_024),
                    ],
                    total_count: 3,
                    truncated: false,
                    next_cursor: None,
                },
            ),
            (
                workspace.clone(),
                DirectoryPage {
                    canonical_path: workspace.clone(),
                    home_path: home.clone(),
                    parent_path: Some(home.clone()),
                    entries: vec![
                        dir_entry("src", &format!("{workspace}/src"), "src"),
                        file_entry(
                            "README.md",
                            &format!("{workspace}/README.md"),
                            "README.md",
                            2_048,
                        ),
                        file_entry(
                            "photo.png",
                            &format!("{workspace}/photo.png"),
                            "photo.png",
                            4_096,
                        ),
                    ],
                    total_count: 3,
                    truncated: false,
                    next_cursor: None,
                },
            ),
        ]);
        let searches = HashMap::from([(
            "read".to_owned(),
            WorkspaceSearchPage {
                canonical_root: workspace.clone(),
                entries: vec![
                    file_entry(
                        "README.md",
                        &format!("{workspace}/README.md"),
                        "README.md",
                        2_048,
                    ),
                    file_entry(
                        "reader.rs",
                        &format!("{workspace}/src/reader.rs"),
                        "src/reader.rs",
                        8_192,
                    ),
                ],
                truncated: false,
            },
        )]);
        Self {
            capabilities: RemoteFsCapabilities {
                browse: true,
                mkdir: true,
                file_attachments: true,
                composer_commands: true,
            },
            directories,
            searches,
            offline: false,
            permission_denied: Vec::new(),
        }
    }
}

fn dir_entry(name: &str, full_path: &str, relative: &str) -> RemoteDirEntry {
    RemoteDirEntry {
        name: name.to_owned(),
        full_path: full_path.to_owned(),
        relative_path: relative.to_owned(),
        kind: crate::api::RemoteEntryKind::Directory,
        is_hidden: false,
        size_bytes: 0,
    }
}

fn file_entry(name: &str, full_path: &str, relative: &str, size: u64) -> RemoteDirEntry {
    RemoteDirEntry {
        name: name.to_owned(),
        full_path: full_path.to_owned(),
        relative_path: relative.to_owned(),
        kind: if name.ends_with(".png") {
            crate::api::RemoteEntryKind::Image
        } else {
            crate::api::RemoteEntryKind::File
        },
        is_hidden: false,
        size_bytes: size,
    }
}

/// Seeded completion popup for one scenario.
#[derive(Clone)]
pub struct CompletionSeed {
    pub text: String,
    pub cursor_utf16: u32,
    pub status: AppCompletionStatus,
    pub can_browse: bool,
    pub items: Vec<AppCompletionItem>,
}

/// One scenario descriptor for shell menus and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioSummary {
    pub id: &'static str,
    pub description: &'static str,
}

impl AppController {
    /// Build a controller over one deterministic scenario.
    pub fn for_scenario(id: &str) -> AppResult<Self> {
        let scenario =
            scenario_by_id(id).ok_or_else(|| AppError::new(ErrorCode::UnknownScenario))?;
        let backend = Arc::new(ScenarioBackend::new(scenario.clone()));
        let controller = AppController::with_parts(
            backend,
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            Some(id.to_owned()),
        );
        controller.seed(&scenario);
        Ok(controller)
    }

    /// Build a scenario controller whose attachment downloads materialize a
    /// deterministic PNG into a real purgeable cache directory.
    ///
    /// Only the Debug UI fixture uses this: it lets an XCUITest drive the
    /// production inline-image -> lightbox path without a Host. Production
    /// controllers never receive a scenario attachment directory.
    pub fn for_scenario_with_attachment_cache(
        id: &str,
        attachment_cache_dir: Option<std::path::PathBuf>,
    ) -> AppResult<Self> {
        let scenario =
            scenario_by_id(id).ok_or_else(|| AppError::new(ErrorCode::UnknownScenario))?;
        let mut backend = ScenarioBackend::new(scenario.clone());
        if let Some(dir) = attachment_cache_dir {
            backend = backend.with_attachment_cache_dir(dir);
        }
        let controller = AppController::with_parts(
            Arc::new(backend),
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            Some(id.to_owned()),
        );
        controller.seed(&scenario);
        Ok(controller)
    }

    /// Seed every store from one scenario so a headless reader sees a complete
    /// snapshot before its first dispatch.
    pub(crate) fn seed(&self, scenario: &Scenario) {
        self.seed_state(scenario);
    }

    fn seed_state(&self, scenario: &Scenario) {
        let state = scenario.clone();
        self.update_state(move |app| {
            app.shell.apply_seed(state.shell.clone());
            let mut list = SessionList {
                sessions: state.sessions.clone(),
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: state
                    .sessions
                    .iter()
                    .filter(|session| session.archived)
                    .count() as u32,
                workspaces: crate::cache::workspace_summaries(&state.sessions),
            };
            let agents: Vec<crate::app_state::snapshot::SessionListAgentSummary> = {
                let mut agents = Vec::new();
                for session in &state.sessions {
                    let agent_id = if session.instance_id.is_empty() {
                        "agent-1"
                    } else {
                        session.instance_id.as_str()
                    };
                    if agents.iter().any(
                        |agent: &crate::app_state::snapshot::SessionListAgentSummary| {
                            agent.agent_id == agent_id
                        },
                    ) {
                        continue;
                    }
                    agents.push(crate::app_state::snapshot::SessionListAgentSummary {
                        agent_id: agent_id.to_owned(),
                        name: "DSH".to_owned(),
                        origin: Some("dsh".to_owned()),
                        is_online: true,
                        availability: crate::app_state::snapshot::AgentAvailability::Online,
                        needs_confirmation_count: 0,
                    });
                }
                agents
            };
            list.sessions.retain(|session| !session.archived);
            let generation = app.session_list.begin_load(&state.host_id);
            app.session_list.apply_page(
                generation,
                &state.host_id,
                &list,
                &std::collections::HashMap::new(),
                &agents,
                false,
            );
            let Some(active) = state.active_session.as_deref() else {
                return;
            };
            let session = SessionRef::new(state.host_id.clone(), active.to_owned());
            app.conversation.open(&session);
            app.conversation
                .apply_capabilities(state.capabilities.get(active).cloned(), state.running);
            app.conversation.seed_last_turn_phase(state.last_turn_phase);
            if state.remote_fs.is_some() {
                // The backend already serves the seeded tree; nothing to seed
                // into the store until the picker opens.
            }
            if let Some(seed) = state.remote_browser.clone() {
                app.remote_browser.seed(&seed);
            }
            app.conversation.seed_draft(
                state.draft_text.clone(),
                state.draft_local_uploads.clone(),
                state.draft_remote_refs.clone(),
                state.draft_active_skill.clone(),
            );
            if let Some(seed) = state.completion.clone() {
                let catalog: Vec<AppCompletionItem> = state
                    .composer_commands
                    .iter()
                    .map(|command| AppCompletionItem {
                        id: command.id.clone(),
                        title: command.trigger_name.clone(),
                        subtitle: command.description.clone(),
                        trigger_name: command.trigger_name.clone(),
                        kind: match command.kind {
                            crate::api::ComposerCommandKind::Command => {
                                crate::app_state::snapshot::AppCompletionItemKind::Command
                            }
                            crate::api::ComposerCommandKind::Skill => {
                                crate::app_state::snapshot::AppCompletionItemKind::Skill
                            }
                        },
                        instant: command.instant,
                        path: None,
                    })
                    .collect();
                app.conversation.set_completion_catalog(catalog.clone());
                app.conversation.update_composer(
                    seed.text.clone(),
                    seed.cursor_utf16,
                    &catalog,
                    seed.can_browse,
                    seed.status,
                    seed.items.clone(),
                );
            }
            let page = HistoryPage {
                source: HistorySource::Online,
                projection: "projection".to_owned(),
                complete: false,
                messages: state.history.clone(),
                activities: Vec::new(),
                continuation: None,
            };
            app.conversation.apply_history_snapshot(&HistorySnapshot {
                page,
                continuity: HistoryContinuity::Replacement,
            });
            app.conversation.seed_approvals(state.approvals.clone());
            app.conversation.seed_questions(QuestionView::current(
                QuestionStamp {
                    observation_epoch: "scenario".to_owned(),
                    revision: 1,
                },
                state.questions.clone(),
            ));
            let queue_token = app.conversation.begin_queue();
            app.conversation.apply_queue(queue_token, &state.queue);
            app.conversation.mark_ready();
            app.session_management
                .set_scope(&state.host_id, Some(active));
            app.session_management.seed_catalog(state.catalog.clone());
            app.session_management
                .seed_session_model(state.session_model.clone());
        });
    }
}
