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
    AttachmentDescriptor, AttachmentRequest, BoxFuture, CoreBackend, HostMonitorSubscription,
    LiveActivityRegistrationRequest, PushRegistrationRequest, RetainedOperation,
    RetainedOperations, SendFollowResult, SessionSubscription, ShellStatus,
};
use crate::app_state::controller::{AppController, FixedClock};
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::snapshot::{
    CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo, CloudConnectOutcome,
    CloudDirectoryHostEntry, CloudHostAccess, CloudSnapshot, PushLiveActivityView,
    PushRegistrationView, PushSnapshot, RecoverySignal, SessionActivityPhase, SessionRef,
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
