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
    SessionCapabilities, SessionEvent, SessionEventPayload, SessionKey, SessionList, SessionModel,
    SessionSummary, SourceAvailability, SourceInstance,
};
use crate::conversation::{
    Approval, ApprovalDecision, ApprovalState, AttemptRef, ConversationMessage, MessageRole,
    RunPhase, SessionState, ViewUpdate,
};
use crate::history::{HistoryContinuation, HistoryPage, HistoryPageRequest, HistorySource};
use tokio::sync::mpsc;

use crate::app_state::backend::{
    AttachmentDescriptor, AttachmentRequest, BoxFuture, CoreBackend, HostMonitorSubscription,
    RetainedOperation, RetainedOperations, SendFollowResult, SessionSubscription, ShellStatus,
};
use crate::app_state::controller::{AppController, FixedClock};
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::snapshot::{
    CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo, CloudConnectOutcome,
    CloudDirectoryHostEntry, CloudSnapshot, RecoverySignal, SessionRef,
};

use std::sync::Arc;

const SCENARIO_OBSERVATION: &str = "scenario-observation";

/// One deterministic journey fixture.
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
    pub now_unix_ms: i64,
    pub diagnostics_summary: String,
    /// Retained send and pending control/pairing operations seeded by a
    /// fixture. Production scenarios start with an empty journal.
    pub retained_operations: RetainedOperations,
    /// Display metadata for attachment references outside the loaded window.
    pub attachment_descriptors: HashMap<String, AttachmentDescriptor>,
}

/// One scenario descriptor for shell menus and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioSummary {
    pub id: &'static str,
    pub description: &'static str,
}

fn capabilities(_running: bool) -> SessionCapabilities {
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
        pending_queue_read: true,
        pending_queue_edit: true,
        pending_queue_remove: true,
        pending_queue_steer: true,
        questions_read: true,
        questions_answer_open: true,
        questions_answer_continued: true,
        session_fork: true,
    }
}

fn session(id: &str, title: &str, cwd: &str, updated: i64, running: bool) -> SessionSummary {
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
    }
}

fn provider() -> ModelProvider {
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

fn catalog(failures: Vec<ModelProviderFailure>) -> ModelCatalog {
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

fn session_model(next: Option<ModelChoice>, fallback: bool) -> SessionModel {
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

fn empty_queue(session_id: &str) -> PendingQueue {
    PendingQueue {
        session_id: session_id.to_owned(),
        available: true,
        running: false,
        items: Vec::new(),
    }
}

fn host() -> HostInfo {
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

fn approval() -> ApprovalInfo {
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

fn question_batch(session_id: &str) -> QuestionBatchInfo {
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
            id: "conversation.running-tools",
            description: "Running session with a live tool activity and steering enabled",
        },
        ScenarioSummary {
            id: "sessions.multi-workspace",
            description: "Two workspaces plus an archived session in the switcher",
        },
        ScenarioSummary {
            id: "management.model-picker",
            description: "Model catalog with efforts, a default fallback and one failed provider",
        },
    ]
}

/// Resolve one scenario id.
#[allow(clippy::type_complexity)]
pub fn scenario_by_id(id: &str) -> Option<Scenario> {
    let (id, description, sessions, active, running, history, approvals, questions, failures): (
        &'static str,
        &'static str,
        Vec<SessionSummary>,
        Option<&str>,
        bool,
        Vec<ConversationMessage>,
        Vec<ApprovalInfo>,
        Vec<QuestionBatchInfo>,
        Vec<ModelProviderFailure>,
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
            )
        }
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
        queue: empty_queue(active.unwrap_or_default()),
        approvals,
        questions,
        running,
        now_unix_ms: 1_700_000_500_000,
        diagnostics_summary: "Scenario capture: one Host, no retained failures.".to_owned(),
        host_id,
        sessions,
        active_session: active.map(str::to_owned),
        retained_operations: RetainedOperations::default(),
        attachment_descriptors: HashMap::new(),
    })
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

fn scenario_cloud_directory() -> Vec<CloudDirectoryHostEntry> {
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
    }]
}

fn scenario_cloud() -> CloudSnapshot {
    CloudSnapshot {
        account: Some(scenario_cloud_account()),
        current_session_id: Some("session-scenario".to_owned()),
        directory: scenario_cloud_directory(),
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

fn core_approval(approval: &ApprovalInfo) -> Approval {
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

fn event_payload(session: &SessionKey, payload: SessionEventPayload) -> SessionEvent {
    SessionEvent {
        session: session.clone(),
        observation_id: SCENARIO_OBSERVATION.to_owned(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload,
    }
}

/// In-memory backend driven by one scenario.
pub struct ScenarioBackend {
    scenario: Scenario,
    senders: Mutex<HashMap<String, mpsc::Sender<SessionEvent>>>,
    counter: Mutex<u64>,
    behavior: ScenarioBehavior,
    self_ref: Mutex<Weak<ScenarioBackend>>,
    history_counter: Mutex<u32>,
    echo_counter: Mutex<u32>,
    approval_attempts: Mutex<u32>,
    recover_reads: Mutex<u32>,
    uncertain_command: Mutex<Option<(String, String, std::time::Instant)>>,
    watch_ended_pending: std::sync::atomic::AtomicBool,
    drafts: Mutex<HashMap<String, String>>,
    default_host: Mutex<Option<String>>,
    removed_hosts: Mutex<Vec<String>>,
    identity_reset: std::sync::atomic::AtomicBool,
    diagnostics_cleared: std::sync::atomic::AtomicBool,
    /// Child sessions minted by create/fork, so a follow-up details read
    /// resolves the identity the Host confirmed.
    created_sessions: Mutex<HashMap<String, SessionSummary>>,
    /// Pending-operation status after an explicit recovery, keyed by id.
    recovered_operations: Mutex<HashMap<String, String>>,
}

/// Optional scripted behavior layered on the deterministic scenario data.
#[derive(Debug, Clone, Default)]
pub struct ScenarioBehavior {
    /// Echo the committed user message back from the Host.
    pub echo_user: bool,
    /// Committed assistant reply delivered after a send.
    pub reply_text: Option<String>,
    /// Streamed preview text delivered before the reply.
    pub stream_text: Option<String>,
    /// Report the send as uncertain instead of settled.
    pub send_uncertain: bool,
    /// Report the send as rejected.
    pub send_rejected: bool,
    /// Serve one short history page, fail the first older read, then continue
    /// one message per page.
    pub short_history: bool,
    /// Serve the long transcript in 50-message pages from the newest end.
    pub paged_history: bool,
    /// Reject the first approval decision as stale, then accept the retry.
    pub approval_changed_once: bool,
    /// Keep an answered question batch observable briefly before removal.
    pub delay_question_removal: bool,
    /// Stream one assistant reply as soon as the conversation opens.
    pub stream_on_open: bool,
    /// Close the observation shortly after it opens.
    pub watch_ended_on_open: bool,
    /// Push a short Running phase after a send, then return to Idle.
    pub run_after_send: bool,
    /// Serve the scenario transcript from the local cache read.
    pub cached_history: bool,
    /// Fail the first recovered reply-content read, then succeed.
    pub recover_read_fails_once: bool,
    /// Initial composer draft for the scenario's active session.
    pub draft_text: Option<String>,
    /// Connection state reported by the probe and the seeded shell.
    pub host_connection_state: Option<String>,
    /// Terminal connection code reported alongside the state.
    pub host_connection_code: Option<String>,
    /// Fail every Cloud backend call, exercising the controller's error
    /// scoping without a network.
    pub cloud_failure: bool,
    /// Report a revoked account session from the Cloud refresh.
    pub cloud_unauthorized: bool,
    /// Fail the Standalone pairing attempt before any prompt is published.
    pub pairing_fails: bool,
    /// Never publish a pairing prompt, exercising the prompt window.
    pub pairing_silent: bool,
    /// Confirmed prompt for a pairing attempt. Defaults to the scenario Host.
    pub pairing_prompt: Option<crate::api::PairingPrompt>,
}

impl ScenarioBackend {
    pub fn new(scenario: Scenario) -> Self {
        Self::new_with_behavior(scenario, ScenarioBehavior::default())
    }

    pub fn new_with_behavior(scenario: Scenario, behavior: ScenarioBehavior) -> Self {
        let mut drafts = HashMap::new();
        if let (Some(text), Some(session)) =
            (behavior.draft_text.clone(), scenario.active_session.clone())
        {
            if !text.is_empty() {
                drafts.insert(format!("{}/{}", scenario.host_id, session), text);
            }
        }
        let default_host = scenario.shell.default_host.clone();
        Self {
            scenario,
            senders: Mutex::new(HashMap::new()),
            counter: Mutex::new(0),
            behavior,
            self_ref: Mutex::new(Weak::new()),
            history_counter: Mutex::new(0),
            echo_counter: Mutex::new(0),
            approval_attempts: Mutex::new(0),
            recover_reads: Mutex::new(0),
            uncertain_command: Mutex::new(None),
            watch_ended_pending: std::sync::atomic::AtomicBool::new(true),
            drafts: Mutex::new(drafts),
            default_host: Mutex::new(default_host),
            removed_hosts: Mutex::new(Vec::new()),
            identity_reset: std::sync::atomic::AtomicBool::new(false),
            diagnostics_cleared: std::sync::atomic::AtomicBool::new(false),
            created_sessions: Mutex::new(HashMap::new()),
            recovered_operations: Mutex::new(HashMap::new()),
        }
    }

    fn connection_state(&self) -> crate::api::ConnectionState {
        match self
            .behavior
            .host_connection_state
            .as_deref()
            .unwrap_or("connected")
        {
            "disconnected" => crate::api::ConnectionState::Disconnected,
            "connecting" => crate::api::ConnectionState::Connecting,
            "reconnecting" => crate::api::ConnectionState::Reconnecting,
            "offline" => crate::api::ConnectionState::Offline,
            "revoked" => crate::api::ConnectionState::Revoked,
            _ => crate::api::ConnectionState::Connected,
        }
    }

    fn connection_snapshot(&self, host_id: &str) -> ConnectionSnapshot {
        ConnectionSnapshot {
            host_id: host_id.to_owned(),
            state: self.connection_state(),
            code: self.behavior.host_connection_code.clone(),
            since_unix_ms: self.scenario.now_unix_ms.max(0) as u64,
        }
    }

    pub fn set_self(&self, weak: Weak<ScenarioBackend>) {
        *self.self_ref.lock().expect("scenario self") = weak;
    }

    pub fn scenario(&self) -> &Scenario {
        &self.scenario
    }

    fn key_id(key: &SessionKey) -> String {
        format!("{}/{}", key.host_id, key.session_id)
    }

    fn next_id(&self) -> u64 {
        let mut counter = self.counter.lock().expect("scenario counter");
        *counter += 1;
        *counter
    }

    /// Push one live conversation update into an open observation.
    pub fn push_view_update(&self, key: &SessionKey, update: ViewUpdate) -> bool {
        let sender = {
            let senders = self.senders.lock().expect("scenario senders");
            senders.get(&Self::key_id(key)).cloned()
        };
        let Some(sender) = sender else {
            return false;
        };
        sender
            .try_send(event_payload(
                key,
                SessionEventPayload::Conversation(update),
            ))
            .is_ok()
    }

    /// Push one question facet update into an open observation.
    pub fn push_questions(&self, key: &SessionKey, view: QuestionView) -> bool {
        let sender = {
            let senders = self.senders.lock().expect("scenario senders");
            senders.get(&Self::key_id(key)).cloned()
        };
        let Some(sender) = sender else {
            return false;
        };
        sender
            .try_send(event_payload(key, SessionEventPayload::Questions(view)))
            .is_ok()
    }

    /// Resolve a session the scenario knows: seeded or minted by create/fork.
    fn known_session(&self, key: &SessionKey) -> Option<SessionSummary> {
        if key.host_id != self.scenario.host_id {
            return None;
        }
        let created = self
            .created_sessions
            .lock()
            .expect("created sessions")
            .get(&key.session_id)
            .cloned();
        created.or_else(|| {
            self.scenario
                .sessions
                .iter()
                .find(|session| session.session_id == key.session_id)
                .cloned()
        })
    }

    /// Distinct Agent rows derived from the scenario's session inventory.
    fn scenario_agents(&self) -> Vec<SourceInstance> {
        let mut agents: Vec<SourceInstance> = Vec::new();
        for session in &self.scenario.sessions {
            let agent_id = if session.instance_id.is_empty() {
                "agent-1"
            } else {
                session.instance_id.as_str()
            };
            if agents.iter().any(|agent| agent.agent_id == agent_id) {
                continue;
            }
            agents.push(SourceInstance {
                agent_id: agent_id.to_owned(),
                product: "dsh".to_owned(),
                name: "DSH".to_owned(),
                profile: "default".to_owned(),
                status: "online".to_owned(),
                conflict: false,
                sessions: self
                    .scenario
                    .sessions
                    .iter()
                    .filter(|session| {
                        (if session.instance_id.is_empty() {
                            "agent-1"
                        } else {
                            session.instance_id.as_str()
                        }) == agent_id
                    })
                    .count() as u64,
                clients: 1,
                last_seen_unix_ms: self.scenario.now_unix_ms,
                current_instance_id: None,
                availability: SourceAvailability::Online,
                capabilities: capabilities(self.scenario.running),
                checked: true,
                store_scope: "shared".to_owned(),
            });
        }
        agents
    }

    /// Descriptor for one attachment reference, from the seeded map or the
    /// committed transcript.
    fn attachment_descriptor(&self, reference: &str) -> Option<AttachmentDescriptor> {
        if let Some(descriptor) = self.scenario.attachment_descriptors.get(reference) {
            return Some(descriptor.clone());
        }
        self.scenario.history.iter().find_map(|message| {
            message.blocks.iter().find_map(|block| {
                let Some(crate::conversation::content_block::Content::Attachment(attachment)) =
                    block.content.as_ref()
                else {
                    return None;
                };
                (attachment.attachment_ref == reference).then(|| AttachmentDescriptor {
                    name: attachment.name.clone(),
                    media_type: attachment.media_type.clone(),
                    size: attachment.size,
                    available: attachment.available,
                })
            })
        })
    }

    fn handle(&self, status: OnlineStatus) -> CommandHandle {
        let id = self.next_id();
        CommandHandle {
            request_id: format!("request-{id}"),
            command_id: format!("command-{id}"),
            status,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }
    }
}

impl CoreBackend for ScenarioBackend {
    fn load_shell(&self) -> BoxFuture<'_, CoreResult<ShellStatus>> {
        let mut status = self.scenario.shell.clone();
        if status.service.is_empty() {
            status.service = "standalone".to_owned();
        }
        if status.account_state.is_empty() {
            status.account_state = if status.signed_in {
                "signed_in"
            } else {
                "signed_out"
            }
            .to_owned();
        }
        if status.device_access.is_empty() {
            status.device_access = if status.paired { "ready" } else { "unpaired" }.to_owned();
        }
        let removed = self.removed_hosts.lock().expect("removed hosts").clone();
        status.hosts.retain(|host| !removed.contains(&host.host_id));
        if self
            .identity_reset
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            status.paired = false;
            status.signed_in = false;
            status.hosts.clear();
            status.recovery.clear();
            status.device_access = "unpaired".to_owned();
            status.account_state = "signed_out".to_owned();
        }
        status.default_host = self
            .default_host
            .lock()
            .expect("default host")
            .clone()
            .filter(|host| status.hosts.iter().any(|row| &row.host_id == host));
        status.connections = status
            .hosts
            .iter()
            .map(|host| self.connection_snapshot(&host.host_id))
            .collect();
        Box::pin(async move { Ok(status) })
    }

    fn start_host_monitor(
        &self,
        host_ids: Vec<String>,
    ) -> BoxFuture<'_, CoreResult<HostMonitorSubscription>> {
        let (sender, changes) = mpsc::channel(16);
        let mut hosts = Vec::new();
        for host_id in host_ids {
            if !host_id.is_empty() && !hosts.contains(&host_id) {
                hosts.push(host_id);
            }
        }
        for host_id in hosts {
            let _ = sender.try_send(self.connection_snapshot(&host_id));
        }
        Box::pin(async move { Ok(HostMonitorSubscription { changes }) })
    }

    fn stop_host_monitor(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn load_draft(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<Option<String>>> {
        let key = Self::key_id(key);
        let value = self.drafts.lock().expect("drafts").get(&key).cloned();
        Box::pin(async move { Ok(value) })
    }

    fn save_draft(&self, key: &SessionKey, text: &str) -> BoxFuture<'_, CoreResult<()>> {
        let key = Self::key_id(key);
        let mut drafts = self.drafts.lock().expect("drafts");
        if text.is_empty() {
            drafts.remove(&key);
        } else {
            drafts.insert(key, text.to_owned());
        }
        Box::pin(async { Ok(()) })
    }

    fn clear_draft(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<()>> {
        let key = Self::key_id(key);
        self.drafts.lock().expect("drafts").remove(&key);
        Box::pin(async { Ok(()) })
    }

    fn forget_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        self.identity_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.drafts.lock().expect("drafts").clear();
        *self.default_host.lock().expect("default host") = None;
        Box::pin(async { Ok(()) })
    }

    fn forget_local_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        self.identity_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.drafts.lock().expect("drafts").clear();
        *self.default_host.lock().expect("default host") = None;
        Box::pin(async { Ok(()) })
    }

    fn revoke_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        self.identity_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        *self.default_host.lock().expect("default host") = None;
        Box::pin(async { Ok(()) })
    }

    fn cloud_auth_start(&self) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        let attempt = CloudAuthAttemptInfo {
            url: "https://login.whalerein.test/authorize?state=scenario".to_owned(),
            attempt_id: "0123456789abcdef0123456789abcdef".to_owned(),
        };
        Box::pin(async move { Ok(attempt) })
    }

    fn cloud_auth_start_android(
        &self,
        _environment: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        self.cloud_auth_start()
    }

    fn cloud_auth_recover(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async move { Ok(scenario_cloud_account()) })
    }

    fn cloud_auth_complete(
        &self,
        _callback_url: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async move { Ok(scenario_cloud_account()) })
    }

    fn cloud_auth_cancel(&self) -> BoxFuture<'_, CoreResult<()>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok(()) })
    }

    fn refresh_cloud_account(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        if self.behavior.cloud_failure || self.behavior.cloud_unauthorized {
            return Box::pin(async { Err(CoreError::Unauthorized) });
        }
        Box::pin(async move { Ok(scenario_cloud_account()) })
    }

    fn cloud_sign_out(&self) -> BoxFuture<'_, CoreResult<bool>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok(false) })
    }

    fn cloud_account_sessions(&self) -> BoxFuture<'_, CoreResult<Vec<CloudAccountSessionInfo>>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async {
            Ok(vec![
                CloudAccountSessionInfo {
                    session_id: "session-scenario".to_owned(),
                    instance_id: "ios".to_owned(),
                    expires_at: 1_800_000_000,
                    state: "active".to_owned(),
                },
                CloudAccountSessionInfo {
                    session_id: "session-other".to_owned(),
                    instance_id: "android".to_owned(),
                    expires_at: 1_800_000_600,
                    state: "active".to_owned(),
                },
            ])
        })
    }

    fn cloud_revoke_session(&self, _session_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok("revoked".to_owned()) })
    }

    fn cloud_revoke_all_sessions(&self) -> BoxFuture<'_, CoreResult<String>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok("pending".to_owned()) })
    }

    fn cloud_directory(&self) -> BoxFuture<'_, CoreResult<Vec<CloudDirectoryHostEntry>>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        Box::pin(async { Ok(scenario_cloud_directory()) })
    }

    fn connect_cloud(&self, host_id: &str) -> BoxFuture<'_, CoreResult<CloudConnectOutcome>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        let host_id = host_id.to_owned();
        Box::pin(async move {
            Ok(CloudConnectOutcome {
                operation_id: Some(format!("connect-{host_id}")),
                host_id,
                device_id: "device-scenario".to_owned(),
                fingerprint: "ab".repeat(32),
            })
        })
    }

    fn revoke_cloud_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        if self.behavior.cloud_failure {
            return Box::pin(async { Err(CoreError::HostOffline) });
        }
        let host_id = host_id.to_owned();
        self.removed_hosts
            .lock()
            .expect("removed hosts")
            .push(host_id.clone());
        let mut default = self.default_host.lock().expect("default host");
        if default.as_deref() == Some(host_id.as_str()) {
            *default = None;
        }
        Box::pin(async move { Ok("revoked".to_owned()) })
    }

    fn pair_standalone(
        &self,
        _invitation: &str,
        prompt: mpsc::UnboundedSender<crate::api::PairingPrompt>,
        mut decision: mpsc::UnboundedReceiver<crate::api::PairingDecision>,
    ) -> BoxFuture<'_, CoreResult<crate::api::PairingOutcome>> {
        let behavior = self.behavior.clone();
        let host_id = self.scenario.host_id.clone();
        let device_id = format!("device-{host_id}");
        Box::pin(async move {
            if behavior.pairing_fails {
                return Err(CoreError::Unavailable("pairing is unavailable".into()));
            }
            let prompt_value = behavior
                .pairing_prompt
                .clone()
                .unwrap_or_else(|| scenario_pairing_prompt(&host_id));
            if !behavior.pairing_silent {
                let _ = prompt.send(prompt_value.clone());
            }
            let decision = decision
                .recv()
                .await
                .unwrap_or_else(crate::api::PairingDecision::reject);
            if !decision.approve {
                return Err(CoreError::PairingCancelled);
            }
            if let Some(expected) = decision.expected_fingerprint {
                let expected = crate::util::normalize_fingerprint(&expected);
                if expected != prompt_value.fingerprint {
                    return Err(CoreError::FingerprintMismatch {
                        expected,
                        actual: prompt_value.fingerprint.clone(),
                    });
                }
            }
            Ok(crate::api::PairingOutcome {
                operation_id: None,
                host_id: prompt_value.host_id,
                device_id,
                fingerprint: prompt_value.fingerprint,
                access_url: prompt_value.access_url,
                host_grant_id: None,
            })
        })
    }

    fn select_default_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        let exists = self
            .scenario
            .shell
            .hosts
            .iter()
            .any(|host| host.host_id == host_id)
            && !self
                .removed_hosts
                .lock()
                .expect("removed hosts")
                .iter()
                .any(|removed| removed == host_id);
        if !exists {
            return Box::pin(async { Err(CoreError::NotFound("Host is not authorized".into())) });
        }
        *self.default_host.lock().expect("default host") = Some(host_id.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn clear_diagnostics(&self) -> BoxFuture<'_, CoreResult<()>> {
        self.diagnostics_cleared
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn connect_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<ConnectionSnapshot>> {
        let host_id = host_id.to_owned();
        Box::pin(async move {
            Ok(ConnectionSnapshot {
                host_id,
                state: crate::api::ConnectionState::Connected,
                code: None,
                since_unix_ms: 0,
            })
        })
    }

    fn disconnect_host(&self, _host_id: &str) {}

    fn load_sessions(&self, host_id: &str) -> BoxFuture<'_, CoreResult<SessionList>> {
        let host_id = host_id.to_owned();
        let sessions = self.scenario.sessions.clone();
        Box::pin(async move {
            if host_id != self.scenario.host_id {
                return Err(CoreError::NotFound("host".into()));
            }
            Ok(SessionList {
                sessions,
                source: "remote".to_owned(),
                complete: true,
            })
        })
    }

    fn load_session_capabilities(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
        let value = self.scenario.capabilities.get(&key.session_id).cloned();
        Box::pin(async move { Ok(value) })
    }

    fn load_model_catalog(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let catalog = self.scenario.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn load_session_details(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionSummary>> {
        let session = self
            .known_session(key)
            .ok_or_else(|| CoreError::NotFound("session details are unavailable".into()));
        Box::pin(async move { session })
    }

    fn load_session_agents(&self, host_id: &str) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        let agents = if host_id == self.scenario.host_id {
            self.scenario_agents()
        } else {
            Vec::new()
        };
        Box::pin(async move { Ok(agents) })
    }

    fn load_session_create_agents(
        &self,
        host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        let agents = if host_id == self.scenario.host_id {
            self.scenario_agents()
        } else {
            Vec::new()
        };
        Box::pin(async move { Ok(agents) })
    }

    fn session_create_supported(&self, host_id: &str) -> BoxFuture<'_, CoreResult<bool>> {
        let supported = host_id == self.scenario.host_id;
        Box::pin(async move { Ok(supported) })
    }

    fn load_host_model_catalog(
        &self,
        _host_id: &str,
        _instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let catalog = self.scenario.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn load_session_model_catalog(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        let catalog = self.scenario.catalog.clone();
        Box::pin(async move { Ok(catalog) })
    }

    fn describe_attachment(
        &self,
        _key: &SessionKey,
        reference: &str,
    ) -> BoxFuture<'_, CoreResult<AttachmentDescriptor>> {
        let descriptor = self
            .attachment_descriptor(reference)
            .ok_or_else(|| CoreError::NotFound("attachment occurrence is unavailable".into()));
        Box::pin(async move { descriptor })
    }

    fn load_retained_operations(&self) -> BoxFuture<'_, CoreResult<RetainedOperations>> {
        let mut operations = self.scenario.retained_operations.clone();
        let recovered = self
            .recovered_operations
            .lock()
            .expect("recovered operations")
            .clone();
        for operation in operations
            .retained
            .iter_mut()
            .chain(operations.pending.iter_mut())
        {
            if let Some(status) = recovered.get(&operation.operation_id) {
                operation.status = status.clone();
            }
        }
        Box::pin(async move { Ok(operations) })
    }

    fn recover_pending_command(
        &self,
        operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<RetainedOperation>> {
        let pending = self
            .scenario
            .retained_operations
            .pending
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .cloned();
        let Some(mut operation) = pending else {
            return Box::pin(async {
                Err(CoreError::NotFound(
                    "operation is not retained for recovery".into(),
                ))
            });
        };
        operation.status = "confirmed".to_owned();
        if operation.kind == "control" {
            operation.receipt = Some(self.handle(OnlineStatus::Succeeded));
        }
        self.recovered_operations
            .lock()
            .expect("recovered operations")
            .insert(operation_id.to_owned(), operation.status.clone());
        Box::pin(async move { Ok(operation) })
    }

    fn read_session_model(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionModel>> {
        let model = self.scenario.session_model.clone();
        Box::pin(async move { Ok(model) })
    }

    fn select_session_model(
        &self,
        _key: &SessionKey,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let selected = ModelChoice {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        };
        let mut handle = self.handle(OnlineStatus::Succeeded);
        handle.model_selection = Some(ModelSelectionReceipt {
            selected: Some(selected),
            effect_scope: "session".to_owned(),
            default_persistence: "persisted".to_owned(),
        });
        Box::pin(async move { Ok(handle) })
    }

    fn create_session(
        &self,
        _host_id: &str,
        _input: CreateSessionInput,
        _instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let id = self.next_id();
        let session_id = format!("session-created-{id}");
        let summary = SessionSummary {
            session_id: session_id.clone(),
            title: "New session".to_owned(),
            cwd: String::new(),
            created_at_unix_ms: self.scenario.now_unix_ms,
            updated_at_unix_ms: self.scenario.now_unix_ms,
            running: false,
            agent_available: true,
            blank: true,
            parent_session_id: String::new(),
            origin: "native".to_owned(),
            history_cursor: String::new(),
            source_capabilities: Some(capabilities(false)),
            queued_prompts: 0,
            archived: false,
            instance_id: "agent-1".to_owned(),
        };
        self.created_sessions
            .lock()
            .expect("created sessions")
            .insert(session_id.clone(), summary);
        let mut handle = self.handle(OnlineStatus::Succeeded);
        handle.lifecycle_receipt = Some(LifecycleReceipt {
            session_id,
            parent_session_id: None,
            operation: "create".to_owned(),
            disposition: "READY".to_owned(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
        });
        Box::pin(async move { Ok(handle) })
    }

    fn fork_session(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ForkOutcome>> {
        let parent = key.session_id.clone();
        let child_id = format!("{parent}-fork");
        let mut child = self.known_session(key).unwrap_or_else(|| {
            session(
                &parent,
                "Forked session",
                "/work/whalerein",
                self.scenario.now_unix_ms,
                false,
            )
        });
        child.session_id = child_id.clone();
        child.parent_session_id = parent.clone();
        child.blank = true;
        self.created_sessions
            .lock()
            .expect("created sessions")
            .insert(child_id.clone(), child);
        let mut handle = self.handle(OnlineStatus::Succeeded);
        handle.lifecycle_receipt = Some(LifecycleReceipt {
            session_id: child_id,
            parent_session_id: Some(parent),
            operation: "fork".to_owned(),
            disposition: "READY".to_owned(),
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            warning_detail: None,
        });
        Box::pin(async move {
            Ok(ForkOutcome {
                handle,
                working_directory: Some("/work/whalerein".to_owned()),
                working_directory_error: None,
            })
        })
    }

    fn load_history(
        &self,
        key: &SessionKey,
        continuation: Option<String>,
    ) -> BoxFuture<'_, CoreResult<HistoryPage>> {
        let session = key.clone();
        let messages = self.scenario.history.clone();
        let short = self.behavior.short_history;
        let paged = self.behavior.paged_history;
        let page = if paged {
            let start = continuation
                .as_ref()
                .map(|continuation| continuation.to_string())
                .and_then(|token| token.parse::<usize>().ok())
                .unwrap_or(messages.len().saturating_sub(50));
            paged_page(&messages, start)
        } else if short {
            let mut counter = self.history_counter.lock().expect("history counter");
            match continuation {
                None => HistoryPage {
                    source: HistorySource::Online,
                    projection: "projection".to_owned(),
                    complete: false,
                    messages: messages
                        .iter()
                        .filter(|message| message.message_id == "short-3")
                        .cloned()
                        .collect(),
                    activities: Vec::new(),
                    continuation: Some("short-older-1".parse().expect("short continuation")),
                },
                Some(_) => {
                    *counter += 1;
                    if *counter == 1 {
                        return Box::pin(async move {
                            Err(CoreError::NotFound("short history read".into()))
                        });
                    }
                    let (id, next): (&str, Option<HistoryContinuation>) = if *counter == 2 {
                        (
                            "short-2",
                            Some("short-older-2".parse().expect("short continuation")),
                        )
                    } else {
                        ("short-1", None)
                    };
                    HistoryPage {
                        source: HistorySource::Online,
                        projection: "projection".to_owned(),
                        complete: next.is_none(),
                        messages: vec![fixture_message(
                            id,
                            MessageRole::Assistant,
                            &format!("Short history {id}"),
                            1_761_000_000_000 - (*counter as i64) * 1_000,
                        )],
                        activities: Vec::new(),
                        continuation: next,
                    }
                }
            }
        } else {
            HistoryPage {
                source: HistorySource::Online,
                projection: "projection".to_owned(),
                complete: true,
                messages,
                activities: Vec::new(),
                continuation: None,
            }
        };
        Box::pin(async move {
            let _ = HistoryPageRequest::new(session);
            Ok(page)
        })
    }

    fn send_message(
        &self,
        key: &SessionKey,
        text: &str,
        _delivery: DeliveryMode,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let status = if self.behavior.send_rejected {
            OnlineStatus::Rejected
        } else if self.behavior.send_uncertain {
            OnlineStatus::Unknown
        } else {
            OnlineStatus::Succeeded
        };
        let mut handle = self.handle(status);
        let id = self.next_id();
        if self.behavior.send_rejected || self.behavior.send_uncertain {
            handle.message_id = None;
        } else {
            handle.message_id = Some(format!("committed-{id}"));
        }
        handle.delivery_id = Some(format!("delivery-{id}"));
        let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
        let behavior = self.behavior.clone();
        let scenario_state = self.scenario.clone();
        let echo_id = {
            let mut counter = self.echo_counter.lock().expect("echo counter");
            *counter += 1;
            *counter
        };
        if self.behavior.echo_user {
            handle.message_id = Some(format!("msg-echo-cmd-{echo_id:04}"));
        }
        if self.behavior.send_uncertain {
            *self.uncertain_command.lock().expect("uncertain command") = Some((
                handle.command_id.clone(),
                handle.request_id.clone(),
                std::time::Instant::now(),
            ));
        }
        let last_history_at = self
            .scenario
            .history
            .last()
            .map(|message| message.authored_at_unix_ms)
            .unwrap_or(0);
        let now_unix_ms = self.scenario.now_unix_ms.max(last_history_at + 1_000);
        let key = key.clone();
        let text = text.to_owned();
        Box::pin(async move {
            if let Some(backend) = backend {
                tokio::spawn(async move {
                    if behavior.run_after_send {
                        let running = SessionState {
                            session: Some(key.clone()),
                            live_epoch: "scenario".to_owned(),
                            revision: 2,
                            history_head: String::new(),
                            projection_id: "projection".to_owned(),
                            run_phase: RunPhase::Running,
                            approvals: scenario_state.approvals.iter().map(core_approval).collect(),
                        };
                        backend.push_view_update(&key, ViewUpdate::State(running));
                        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                        let idle = SessionState {
                            session: Some(key.clone()),
                            live_epoch: "scenario".to_owned(),
                            revision: 3,
                            history_head: String::new(),
                            projection_id: "projection".to_owned(),
                            run_phase: RunPhase::Idle,
                            approvals: scenario_state.approvals.iter().map(core_approval).collect(),
                        };
                        backend.push_view_update(&key, ViewUpdate::State(idle));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                    if behavior.echo_user {
                        backend.push_view_update(
                            &key,
                            ViewUpdate::Message {
                                message: fixture_message(
                                    &format!("msg-echo-cmd-{echo_id:04}"),
                                    MessageRole::User,
                                    &text,
                                    now_unix_ms + id as i64,
                                ),
                                origin: None,
                                preview_prefix: None,
                            },
                        );
                    }
                    if let Some(stream) = behavior.stream_text.as_deref() {
                        backend.push_view_update(
                            &key,
                            ViewUpdate::Preview {
                                attempt: AttemptRef {
                                    live_epoch: "fixture".to_owned(),
                                    attempt_id: format!("attempt-{id}"),
                                },
                                block_id: format!("preview-{id}"),
                                kind: crate::conversation::BlockKind::Text,
                                text: stream.to_owned(),
                                replace: false,
                                incomplete: true,
                            },
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(6_000)).await;
                    if let Some(reply) = behavior.reply_text.as_deref() {
                        backend.push_view_update(
                            &key,
                            ViewUpdate::Message {
                                message: fixture_message(
                                    &format!("reply-{id}"),
                                    MessageRole::Assistant,
                                    reply,
                                    now_unix_ms + 10_000_000 + id as i64,
                                ),
                                origin: None,
                                preview_prefix: None,
                            },
                        );
                    }
                });
            }
            Ok(handle)
        })
    }

    fn load_cached_history(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<Vec<ConversationMessage>>>> {
        let messages = self
            .behavior
            .cached_history
            .then(|| self.scenario.history.clone());
        Box::pin(async move { Ok(messages) })
    }

    fn recover_send(
        &self,
        key: &SessionKey,
        operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        let session = key.clone();
        let pending = self
            .uncertain_command
            .lock()
            .expect("uncertain command")
            .clone();
        let attempt = {
            let mut reads = self.recover_reads.lock().expect("recover reads");
            let attempt = *reads;
            *reads += 1;
            attempt
        };
        let fails_once = self.behavior.recover_read_fails_once && attempt == 0;
        let authored_at = self.scenario.now_unix_ms + 1_000;
        let operation_id = operation_id.to_owned();
        Box::pin(async move {
            let Some((command_id, request_id, _started)) = pending else {
                return Ok(None);
            };
            if request_id != operation_id {
                return Ok(None);
            }
            let receipt = CommandHandle {
                request_id,
                command_id,
                status: OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            };
            if fails_once {
                return Ok(Some(SendFollowResult {
                    operation_id: operation_id.clone(),
                    session: session.clone(),
                    reply: Some(crate::api::SendReply::Uncertain),
                    receipt: Some(receipt),
                    message: None,
                    read_error: Some(AppError::from_code("timeout")),
                }));
            }
            Ok(Some(SendFollowResult {
                operation_id: operation_id.clone(),
                session: session.clone(),
                reply: Some(crate::api::SendReply::Committed {
                    reference: crate::history::MessageReference::new(
                        session.clone(),
                        format!("recovered-message-{operation_id}"),
                        "scenario-locator",
                        "scenario-projection",
                    )
                    .expect("scenario reference"),
                }),
                receipt: Some(receipt),
                message: Some(fixture_message(
                    &format!("recovered-{operation_id}"),
                    MessageRole::Assistant,
                    "recovered reply",
                    authored_at,
                )),
                read_error: None,
            }))
        })
    }

    fn recover_retained_send(
        &self,
        operation_id: &str,
        follow: bool,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        // Scenario operations carry their own session in the journal.
        let retained = self
            .scenario
            .retained_operations
            .retained
            .iter()
            .find(|operation| operation.operation_id == operation_id)
            .cloned();
        let Some(operation) = retained else {
            return self.recover_send(
                &SessionKey {
                    host_id: self.scenario.host_id.clone(),
                    session_id: self.scenario.active_session.clone().unwrap_or_default(),
                },
                operation_id,
            );
        };
        let (Some(host_id), Some(session_id)) =
            (operation.host_id.clone(), operation.session_id.clone())
        else {
            return Box::pin(async { Ok(None) });
        };
        let key = SessionKey {
            host_id,
            session_id,
        };
        let pending_matches = self
            .uncertain_command
            .lock()
            .ok()
            .and_then(|pending| {
                pending
                    .as_ref()
                    .map(|(_, request_id, _)| request_id.clone())
            })
            .is_some_and(|request_id| request_id == operation_id);
        if pending_matches {
            return self.recover_send(&key, operation_id);
        }
        let operation_id = operation_id.to_owned();
        let authored_at = self.scenario.now_unix_ms + 1_000;
        Box::pin(async move {
            let receipt = CommandHandle {
                request_id: operation_id.clone(),
                command_id: format!("command-{operation_id}"),
                status: OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            };
            let reply = if follow {
                Some(crate::api::SendReply::Committed {
                    reference: crate::history::MessageReference::new(
                        key.clone(),
                        format!("recovered-message-{operation_id}"),
                        "scenario-locator",
                        "scenario-projection",
                    )
                    .expect("scenario reference"),
                })
            } else {
                None
            };
            Ok(Some(SendFollowResult {
                operation_id: operation_id.clone(),
                session: key,
                reply,
                receipt: Some(receipt),
                message: follow.then(|| {
                    fixture_message(
                        &format!("recovered-{operation_id}"),
                        MessageRole::Assistant,
                        "recovered reply",
                        authored_at,
                    )
                }),
                read_error: None,
            }))
        })
    }

    fn read_history_message(
        &self,
        reference: &crate::history::MessageReference,
    ) -> BoxFuture<'_, CoreResult<ConversationMessage>> {
        let message = fixture_message(
            reference.message_id(),
            MessageRole::Assistant,
            "recovered reply",
            self.scenario.now_unix_ms + 2_000,
        );
        Box::pin(async move { Ok(message) })
    }

    fn load_cached_message_count(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<u32>> {
        let count = if self.behavior.cached_history {
            u32::try_from(self.scenario.history.len()).unwrap_or(u32::MAX)
        } else {
            0
        };
        Box::pin(async move { Ok(count) })
    }

    fn refresh_command(
        &self,
        _key: &SessionKey,
        command_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<CommandHandle>>> {
        let command_id = command_id.to_owned();
        let pending = self
            .uncertain_command
            .lock()
            .expect("uncertain command")
            .clone();
        Box::pin(async move {
            let Some((id, _, started)) = pending else {
                return Ok(None);
            };
            if id != command_id || started.elapsed() < std::time::Duration::from_secs(2) {
                return Ok(None);
            }
            let mut handle = CommandHandle {
                request_id: "req-refresh".to_owned(),
                command_id: id,
                status: OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            };
            handle.request_id = "req-refresh".to_owned();
            Ok(Some(handle))
        })
    }

    fn load_queue(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<PendingQueue>> {
        let queue = self.scenario.queue.clone();
        Box::pin(async move { Ok(queue) })
    }

    fn mutate_queue(
        &self,
        _key: &SessionKey,
        _item_id: &str,
        _action: PendingQueueAction,
        _text: &str,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let handle = self.handle(OnlineStatus::Succeeded);
        Box::pin(async move { Ok(handle) })
    }

    fn interrupt(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let handle = self.handle(OnlineStatus::Succeeded);
        Box::pin(async move { Ok(handle) })
    }

    fn wait_for_quiescence(
        &self,
        key: &SessionKey,
        _timeout_ms: u64,
    ) -> BoxFuture<'_, CoreResult<crate::api::WaitObservation>> {
        let observation = crate::api::WaitObservation {
            session_id: key.session_id.clone(),
            reason: crate::api::WaitReason::Idle,
            state: crate::api::WaitState {
                active: false,
                running: false,
                queue_available: false,
                pending_input: Vec::new(),
            },
        };
        Box::pin(async move { Ok(observation) })
    }

    fn resolve_approval(
        &self,
        _host_id: &str,
        _approval_id: &str,
        _approve: bool,
        _digest: &[u8],
        _version: i64,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        if self.behavior.approval_changed_once {
            let mut attempts = self.approval_attempts.lock().expect("approval attempts");
            *attempts += 1;
            if *attempts == 1 {
                return Box::pin(
                    async move { Err(CoreError::Conflict("approval changed".into())) },
                );
            }
        }
        let handle = self.handle(OnlineStatus::Succeeded);
        Box::pin(async move { Ok(handle) })
    }

    fn answer_questions(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        _answers: Vec<QuestionAnswer>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        let batch_id = batch.batch_id.clone();
        let key = key.clone();
        let delay_removal = self.behavior.delay_question_removal;
        let settled = QuestionBatchInfo {
            phase: "QUESTION_SETTLED".to_owned(),
            answerable: false,
            ..batch.clone()
        };
        let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
        if let Some(backend) = backend {
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                if delay_removal {
                    let view = QuestionView::current(
                        QuestionStamp {
                            observation_epoch: "scenario".to_owned(),
                            revision: 2,
                        },
                        vec![settled],
                    );
                    backend.push_questions(&key, view);
                    tokio::time::sleep(std::time::Duration::from_millis(6_000)).await;
                }
                let removed = QuestionView::current(
                    QuestionStamp {
                        observation_epoch: "scenario".to_owned(),
                        revision: 2,
                    },
                    Vec::new(),
                );
                backend.push_questions(&key, removed);
            });
        }
        let mut handle = self.handle(OnlineStatus::Succeeded);
        handle.question_receipt = Some(crate::api::QuestionReceiptInfo {
            batch_id,
            phase: "QUESTION_SETTLED".to_owned(),
        });
        Box::pin(async move { Ok(handle) })
    }

    fn observe(
        &self,
        key: &SessionKey,
        interests: ObservationInterests,
    ) -> BoxFuture<'_, CoreResult<SessionSubscription>> {
        let key = key.clone();
        let scenario = self.scenario.clone();
        let id = Self::key_id(&key);
        let (sender, events) = mpsc::channel(128);
        let session_id = key.session_id.clone();
        let running = scenario
            .sessions
            .iter()
            .find(|session| session.session_id == session_id)
            .is_some_and(|session| session.running);
        if interests.conversation {
            let page = if self.behavior.paged_history {
                paged_page(&scenario.history, scenario.history.len().saturating_sub(50))
            } else if self.behavior.short_history {
                HistoryPage {
                    source: HistorySource::Online,
                    projection: "projection".to_owned(),
                    complete: false,
                    messages: scenario
                        .history
                        .iter()
                        .filter(|message| message.message_id == "short-3")
                        .cloned()
                        .collect(),
                    activities: Vec::new(),
                    continuation: Some(
                        "short-older-1".parse().expect("short history continuation"),
                    ),
                }
            } else {
                HistoryPage {
                    source: HistorySource::Online,
                    projection: "projection".to_owned(),
                    complete: true,
                    messages: scenario.history.clone(),
                    activities: Vec::new(),
                    continuation: None,
                }
            };
            let state = SessionState {
                session: Some(key.clone()),
                live_epoch: "scenario".to_owned(),
                revision: 1,
                history_head: String::new(),
                projection_id: "projection".to_owned(),
                run_phase: if running {
                    RunPhase::Running
                } else {
                    RunPhase::Idle
                },
                approvals: scenario.approvals.iter().map(core_approval).collect(),
            };
            let _ = sender.try_send(event_payload(
                &key,
                SessionEventPayload::Conversation(ViewUpdate::State(state)),
            ));
            let _ = sender.try_send(event_payload(
                &key,
                SessionEventPayload::HistorySnapshot(HistorySnapshot {
                    page,
                    continuity: HistoryContinuity::Replacement,
                }),
            ));
        }
        if interests.questions {
            let batches = scenario.questions.clone();
            let view = if batches.is_empty() {
                QuestionView::current(
                    QuestionStamp {
                        observation_epoch: "scenario".to_owned(),
                        revision: 1,
                    },
                    Vec::new(),
                )
            } else {
                QuestionView::current(
                    QuestionStamp {
                        observation_epoch: "scenario".to_owned(),
                        revision: 1,
                    },
                    batches,
                )
            };
            let _ = sender.try_send(event_payload(&key, SessionEventPayload::Questions(view)));
        }
        {
            let mut senders = self.senders.lock().expect("scenario senders");
            senders.insert(id.clone(), sender);
        }
        if self.behavior.watch_ended_on_open
            && self
                .watch_ended_pending
                .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
            if let Some(backend) = backend {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(1_000)).await;
                    backend
                        .senders
                        .lock()
                        .expect("scenario senders")
                        .remove(&id);
                });
            }
        }
        if self.behavior.stream_on_open {
            let backend = self.self_ref.lock().ok().and_then(|weak| weak.upgrade());
            let key = key.clone();
            let now_unix_ms = self.scenario.now_unix_ms;
            if let Some(backend) = backend {
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
                    let _ = backend.push_view_update(
                        &key,
                        ViewUpdate::Preview {
                            attempt: AttemptRef {
                                live_epoch: "fixture".to_owned(),
                                attempt_id: "attempt-live".to_owned(),
                            },
                            block_id: "preview-live".to_owned(),
                            kind: crate::conversation::BlockKind::Text,
                            text: "Streaming fixture reply".to_owned(),
                            replace: false,
                            incomplete: true,
                        },
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(10_000)).await;
                    let _ = backend.push_view_update(
                        &key,
                        ViewUpdate::Message {
                            message: fixture_message(
                                "msg-live-0001",
                                MessageRole::Assistant,
                                "Completed fixture reply",
                                now_unix_ms + 10_000,
                            ),
                            origin: None,
                            preview_prefix: None,
                        },
                    );
                });
            }
        }
        Box::pin(async move { Ok(SessionSubscription { events }) })
    }

    fn load_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
        let cleared = self
            .diagnostics_cleared
            .load(std::sync::atomic::Ordering::SeqCst);
        let summary = if cleared {
            String::new()
        } else {
            self.scenario.diagnostics_summary.clone()
        };
        Box::pin(async move {
            Ok(DiagnosticsSnapshot {
                schema: "whalerein/diagnostics/v1".to_owned(),
                capture_id: "scenario-capture".to_owned(),
                capture_time_unix_ms: 1_700_000_500_000,
                bytes: b"scenario report".to_vec(),
                text: "scenario report".to_owned(),
                summary,
                redaction_fields: vec!["host".to_owned()],
                last_failure_code: None,
                hosts: vec![DiagnosticsHost {
                    label: "host-1".to_owned(),
                    host_ref: "local".to_owned(),
                    connection_state: "connected".to_owned(),
                }],
            })
        })
    }

    fn refresh_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
        self.load_diagnostics()
    }

    fn export_diagnostics(&self, path: &str) -> BoxFuture<'_, CoreResult<ExportManifest>> {
        let path = path.to_owned();
        Box::pin(async move {
            Ok(ExportManifest {
                schema: "whalerein/diagnostics/v1".to_owned(),
                path,
                fields: Vec::new(),
                redactions: vec!["host".to_owned()],
                bytes: 15,
                capture_id: "scenario-capture".to_owned(),
                capture_time_unix_ms: 1_700_000_500_000,
            })
        })
    }

    fn download_attachment(
        &self,
        request: AttachmentRequest,
        progress: mpsc::UnboundedSender<DownloadProgress>,
        _cancellation: Cancellation,
    ) -> BoxFuture<'_, CoreResult<DownloadOutcome>> {
        Box::pin(async move {
            let _ = progress.send(DownloadProgress {
                received: 0,
                total: 5,
            });
            let _ = progress.send(DownloadProgress {
                received: 5,
                total: 5,
            });
            let name = request
                .file_name
                .clone()
                .unwrap_or_else(|| "attachment.bin".to_owned());
            let path = std::path::Path::new(&request.destination)
                .join(&name)
                .to_string_lossy()
                .into_owned();
            Ok(DownloadOutcome {
                path: path.into(),
                name,
                bytes: 5,
                sha256: "sha".to_owned(),
                media_type: "application/octet-stream".to_owned(),
                verified: true,
            })
        })
    }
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

    /// Seed every store from one scenario so a headless reader sees a complete
    /// snapshot before its first dispatch.
    pub(crate) fn seed(&self, scenario: &Scenario) {
        self.seed_state(scenario);
    }

    fn seed_state(&self, scenario: &Scenario) {
        let state = scenario.clone();
        self.update_state(move |app| {
            app.shell.apply_seed(state.shell.clone());
            let list = SessionList {
                sessions: state.sessions.clone(),
                source: "remote".to_owned(),
                complete: true,
            };
            app.session_list.apply(&state.host_id, &list);
            let Some(active) = state.active_session.as_deref() else {
                return;
            };
            let session = SessionRef::new(state.host_id.clone(), active.to_owned());
            app.conversation.open(&session);
            app.conversation
                .apply_capabilities(state.capabilities.get(active).cloned(), state.running);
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
            app.conversation.apply_queue(&state.queue);
            app.conversation.mark_ready();
            app.session_management
                .set_scope(&state.host_id, Some(active));
            app.session_management.apply_catalog(state.catalog.clone());
            app.session_management
                .apply_session_model(state.session_model.clone());
        });
    }
}

/// Attempt reference helper for live scenario pushes.
pub fn scenario_attempt(attempt_id: &str) -> AttemptRef {
    AttemptRef {
        live_epoch: "scenario".to_owned(),
        attempt_id: attempt_id.to_owned(),
    }
}
fn paged_page(messages: &[ConversationMessage], start: usize) -> HistoryPage {
    let end = start.saturating_add(50).min(messages.len());
    let start = start.min(end);
    let previous = start.saturating_sub(50);
    HistoryPage {
        source: HistorySource::Online,
        projection: "projection".to_owned(),
        complete: start == 0,
        messages: messages[start..end].to_vec(),
        activities: Vec::new(),
        continuation: (start > 0).then(|| {
            previous
                .to_string()
                .parse()
                .expect("paged history continuation")
        }),
    }
}

fn fixture_message(id: &str, role: MessageRole, text: &str, at: i64) -> ConversationMessage {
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

#[cfg(test)]
mod refresh_command_tests {
    use super::*;
    use crate::app_state::action::AppAction;
    use crate::app_state::snapshot::{
        AppCommandStatus, AppDeliveryChoice, SessionRef, StoreScope, StoreSnapshot,
    };

    #[tokio::test]
    async fn uncertain_send_refreshes_to_settled() {
        let mut scenario = scenario_by_id("conversation.idle-ready").expect("scenario");
        let behavior = ScenarioBehavior {
            send_uncertain: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario.clone(),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        scenario.active_session = scenario.sessions.first().map(|s| s.session_id.clone());
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        controller
            .dispatch(AppAction::SendMessage {
                text: "uncertain journey".to_owned(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
            .expect("send");
        let status = match controller.snapshot(StoreScope::Conversation) {
            StoreSnapshot::Conversation(conversation) => conversation.command.status,
            _ => panic!("conversation"),
        };
        assert_eq!(status, AppCommandStatus::Uncertain);
        tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
        controller
            .dispatch(AppAction::RefreshCommand)
            .await
            .expect("refresh");
        let status = match controller.snapshot(StoreScope::Conversation) {
            StoreSnapshot::Conversation(conversation) => conversation.command.status,
            _ => panic!("conversation"),
        };
        assert_eq!(status, AppCommandStatus::Settled);
    }
}

#[cfg(test)]
mod cached_and_recovery_tests {
    use super::*;
    use crate::app_state::action::AppAction;
    use crate::app_state::snapshot::{
        AppCommandStatus, AppDeliveryChoice, ConversationSnapshot, SessionRef, StoreScope,
        StoreSnapshot,
    };
    use std::time::Duration;

    fn conversation(controller: &AppController) -> ConversationSnapshot {
        match controller.snapshot(StoreScope::Conversation) {
            StoreSnapshot::Conversation(conversation) => conversation,
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    async fn wait_for_ready(controller: &AppController) {
        for _ in 0..200 {
            let snapshot = conversation(controller);
            if snapshot.status.is_ready() && !snapshot.timeline.is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("conversation did not become ready");
    }

    #[tokio::test]
    async fn cached_history_replaces_the_window_from_the_local_cache() {
        let behavior = ScenarioBehavior {
            cached_history: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;

        controller
            .dispatch(AppAction::LoadCachedHistory)
            .await
            .expect("cached");
        let snapshot = conversation(&controller);
        assert!(snapshot.history.cached);
        assert!(snapshot.history.complete);
        assert!(!snapshot.history.has_more);
        assert!(snapshot.history.error.is_none());
        assert_eq!(snapshot.timeline.len(), 2);
        assert!(snapshot
            .timeline
            .iter()
            .all(|item| item.client_id.is_none()));
    }

    #[tokio::test]
    async fn a_backend_without_a_cache_reports_not_found() {
        let backend = Arc::new(ScenarioBackend::new(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;

        let error = controller
            .dispatch(AppAction::LoadCachedHistory)
            .await
            .expect_err("no cache");
        assert_eq!(error.code, crate::app_state::error::ErrorCode::NotFound);
        let snapshot = conversation(&controller);
        assert!(!snapshot.history.cached);
        assert_eq!(snapshot.timeline.len(), 2);
    }

    #[tokio::test]
    async fn recover_send_settles_the_original_uncertain_operation() {
        let behavior = ScenarioBehavior {
            send_uncertain: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;
        controller
            .dispatch(AppAction::SendMessage {
                text: "uncertain journey".to_owned(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
            .expect("send");
        let uncertain = conversation(&controller);
        assert_eq!(uncertain.command.status, AppCommandStatus::Uncertain);
        let operation_id = uncertain.command.request_id.clone().expect("request id");

        controller
            .dispatch(AppAction::RecoverSend)
            .await
            .expect("recover");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert_eq!(
            snapshot.command.request_id.as_deref(),
            Some(operation_id.as_str()),
            "recovery keeps the original operation identity"
        );
        assert!(snapshot.command.reply_error.is_none());
        assert!(snapshot
            .timeline
            .iter()
            .any(|item| item.item_id.starts_with("recovered-")));
    }

    #[tokio::test]
    async fn retry_content_read_recovers_the_reply_after_a_read_failure() {
        let behavior = ScenarioBehavior {
            send_uncertain: true,
            recover_read_fails_once: true,
            ..ScenarioBehavior::default()
        };
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario_by_id("conversation.idle-ready").expect("scenario"),
            behavior,
        ));
        backend.set_self(Arc::downgrade(&backend));
        let controller = AppController::new(backend);
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_for_ready(&controller).await;
        controller
            .dispatch(AppAction::SendMessage {
                text: "ambiguous".to_owned(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
            .expect("send");
        controller
            .dispatch(AppAction::RecoverSend)
            .await
            .expect("recover");

        let unread = conversation(&controller);
        assert_eq!(unread.command.status, AppCommandStatus::Settled);
        assert!(unread.command.reply_error.is_some(), "reply must be unread");
        assert!(unread
            .timeline
            .iter()
            .all(|item| !item.item_id.starts_with("recovered-")));

        controller
            .dispatch(AppAction::RetryContentRead)
            .await
            .expect("retry");
        let recovered = conversation(&controller);
        assert!(recovered.command.reply_error.is_none());
        assert!(recovered
            .timeline
            .iter()
            .any(|item| item.item_id.starts_with("recovered-")));
        assert_eq!(recovered.command.status, AppCommandStatus::Settled);
    }
}
