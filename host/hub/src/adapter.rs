//! Product adapter and live-instance contract.
//!
//! The Host owns this interface. A product adapter registers one implementation,
//! discovers candidates, verifies a candidate and returns a live connection.
//! Authorization, routing, journaling and presentation never dispatch on the
//! product key.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::types::{
    ActivityEvent, ApprovalRequest, CapabilitySet, Completeness, ComposerCommand, Decision,
    HistoryCursor, HistoryMessage, HistoryPage, InstanceIdentity, Interests, MessageReplyEvidence,
    NativeCommand, NativeSessionId, QuestionAnswer, QuestionRequest, QueueSnapshot, RejectCode,
    RuntimeState, SessionPage, SessionSummary, SourceEvent, StoreKind,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallState {
    Installed,
    /// Discoverable but not yet integrated (e.g. DSH before its plugin exists).
    InstalledWithoutPlugin,
    NotInstalled,
    Unsupported,
}

/// A read-only discovery result. It carries no authority; attaching is a
/// separate verified step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentCandidate {
    pub product: String,
    /// Product-local durable profile identity. An empty value means discovery
    /// could not prove a stable identity and sharing is unavailable.
    pub agent_key: String,
    pub profile: String,
    pub locator: Option<String>,
    pub display_hint: String,
    pub instance_id: Option<String>,
    /// Adapter-private attachment proof. This may change on each launch and
    /// never participates in logical Agent identity.
    pub registration_key: String,
    pub label: String,
    pub endpoint: EndpointRef,
    pub store: StoreKind,
    pub install: InstallState,
    /// True when the candidate's runtime is active right now.
    pub live: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointRef {
    /// Internal fingerprint used to deduplicate and to prove continuity. Never
    /// placed in a public identifier or diagnostic payload.
    pub fingerprint: String,
    /// Opaque adapter-private descriptor (path, socket or URL).
    pub descriptor: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceFeatures {
    pub live_text: bool,
    pub live_reasoning: bool,
    pub tool_activity: bool,
    pub conversation_notices: bool,
    pub attachments: bool,
    pub history_exact: bool,
    pub questions_read: bool,
    pub questions_answer_continued: bool,
}

impl SourceFeatures {
    pub fn names(self) -> Vec<&'static str> {
        [
            (self.live_text, "live_text"),
            (self.live_reasoning, "live_reasoning"),
            (self.tool_activity, "tool_activity"),
            (self.conversation_notices, "conversation_notices"),
            (self.attachments, "attachments"),
            (self.history_exact, "history_exact"),
            (self.questions_read, "questions_read"),
            (
                self.questions_answer_continued,
                "questions_answer_continued",
            ),
        ]
        .into_iter()
        .filter_map(|(enabled, name)| enabled.then_some(name))
        .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAttachment {
    pub native_handle: String,
    pub media_type: String,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceAttachmentChunk {
    pub data: Vec<u8>,
    pub offset: u64,
    pub total_size: u64,
    pub final_chunk: bool,
    pub sha256: Option<Vec<u8>>,
}

#[derive(Clone)]
pub struct AttachedInstance {
    pub identity: InstanceIdentity,
    pub capabilities: CapabilitySet,
    pub features: SourceFeatures,
    pub connection: Arc<dyn AgentConnection>,
}

#[async_trait]
pub trait AgentAdapter: Send + Sync {
    /// Stable product lookup key used for presentation and registration only.
    fn product_key(&self) -> &'static str;

    /// Human-readable product prefix for newly registered Agent names.
    fn display_name(&self) -> &'static str {
        self.product_key()
    }

    /// Keep setup candidates visible when no runtime is currently available.
    fn keep_unavailable_candidates(&self) -> bool {
        false
    }

    /// Optional owner-facing connector kind. The default comes from the
    /// transport descriptor's scheme.
    fn endpoint_label(&self) -> Option<&'static str> {
        None
    }

    /// Read-only discovery of installed/supported products and running sources.
    async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError>;

    /// True when attachment may start this adapter's own managed runtime.
    fn can_start(&self, _candidate: &AgentCandidate) -> bool {
        false
    }

    /// Verify a candidate and return one live incarnation. The adapter must not
    /// attach to a runtime it cannot prove.
    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError>;
}

/// A live source connection. Dropping it detaches; it never stops native work.
#[async_trait]
pub trait AgentConnection: Send + Sync {
    fn identity(&self) -> &InstanceIdentity;

    fn capabilities(&self) -> &CapabilitySet;

    fn supports(&self, capability: &crate::types::OperationKind) -> bool {
        self.capabilities().contains(capability)
    }

    /// One page of the session inventory. The final complete page for a scope
    /// carries `Completeness::Complete`.
    async fn list_sessions(&self, cursor: Option<String>) -> Result<SessionPage, AdapterError>;

    /// Whether the underlying adapter transport is already closed.
    ///
    /// A closed connection must never be treated as a live incarnation by the
    /// registry; returning `true` allows the supervisor to reattach cleanly.
    fn is_closed(&self) -> bool {
        false
    }

    /// Probe the existing runtime connection before replacing an incarnation.
    async fn probe_live(&self) -> bool {
        !self.is_closed() && self.list_sessions(None).await.is_ok()
    }

    /// Deterministically detach and release connection resources (such as
    /// flushing pending approval cancellations and closing child transports)
    /// before dropping the handle. Default is a no-op for backward compatibility.
    async fn shutdown(&self) {}

    async fn read_history(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError>;

    /// Read at an opening watch cut when the source can pin one.
    async fn read_history_at(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        _cut: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.read_history(session, cursor, limit).await
    }

    /// Read at an opening watch cut with an explicit response byte budget so
    /// adapters that own pagination cursors can trim from the oldest end before
    /// encoding the page.
    async fn read_history_budgeted(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
        _max_bytes: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.read_history_at(session, cursor, cut, limit).await
    }

    /// Resolve one exact message by its canonical id. The default walks the
    /// paged history with a bounded page budget so every adapter with history
    /// support can answer exact reads without a new protocol surface.
    async fn read_history_exact(
        &self,
        session: &NativeSessionId,
        message_id: &str,
    ) -> Result<Option<HistoryMessage>, AdapterError> {
        let mut cursor = None;
        for _ in 0..8 {
            let page = self.read_history(session, cursor.clone(), 200).await?;
            if let Some(message) = page
                .messages
                .into_iter()
                .find(|message| message.message_id == message_id)
            {
                return Ok(Some(message));
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Prove which native message one submitted command produced. A source
    /// that cannot correlate the submission returns `Unsupported`; a source
    /// that looked but cannot bind it returns `Uncertain`.
    async fn read_message_reply(
        &self,
        _session: &NativeSessionId,
        _submitted_message_id: &str,
    ) -> Result<MessageReplyEvidence, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn read_state(&self, session: &NativeSessionId) -> Result<RuntimeState, AdapterError>;

    async fn read_wait_state(
        &self,
        _session: &NativeSessionId,
    ) -> Result<crate::WaitState, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    /// Cancellation stops this observation, never the native turn.
    async fn wait_session(
        &self,
        _session: &NativeSessionId,
        _wait_id: &str,
        _timeout: std::time::Duration,
        _cancel: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<crate::WaitObservation, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn watch(
        &self,
        session: &NativeSessionId,
        interests: Interests,
    ) -> Result<WatchStream, AdapterError>;

    /// Open one connection-wide activity stream for background session-alert
    /// detection across all sessions on this instance, without opening
    /// per-session conversation watches.
    async fn watch_activity(&self) -> Result<mpsc::Receiver<ActivityEvent>, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn models(&self, _session: &NativeSessionId) -> Result<ModelCatalog, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    /// Create one session on this exact instance. The target is already
    /// authorized and selected by the Host.
    async fn create_session(
        &self,
        _request: CreateRequest,
    ) -> Result<CreatedSession, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn queue(&self, _session: &NativeSessionId) -> Result<QueueSnapshot, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn approvals(
        &self,
        _session: Option<&NativeSessionId>,
    ) -> Result<Vec<ApprovalRequest>, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn questions(
        &self,
        _session: Option<&NativeSessionId>,
    ) -> Result<Vec<QuestionRequest>, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    fn supports_question_inventory(&self) -> bool {
        true
    }

    fn supports_question_batches(&self) -> bool {
        false
    }

    async fn question_batches(
        &self,
        _session: &NativeSessionId,
    ) -> Result<crate::question::NativeQuestionInventory, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    /// Fetch deferred question detail for the exact session and source guard
    /// in a passive inventory entry. This operation never claims an answer.
    async fn question_content(
        &self,
        _batch: &crate::question::NativeQuestionBatch,
        _content: crate::question::NativeQuestionContent,
    ) -> Result<Vec<crate::question::NativeQuestionItem>, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    fn supports_question_answer_cancellation(&self) -> bool {
        false
    }

    /// Settle the guarded batch in one source call. A continued reply can
    /// confirm admission without waiting for the Agent to finish its turn.
    async fn answer_question_batch(
        &self,
        _batch: &crate::question::NativeQuestionBatch,
        _answers: &[crate::question::BatchAnswerItem],
        _cancel: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<crate::types::ExecutionOutcome, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    /// Cancel an open guarded question batch, notifying the Agent that the user
    /// dismissed the prompt. Continued batches cannot be cancelled.
    async fn cancel_question_batch(
        &self,
        _batch: &crate::question::NativeQuestionBatch,
    ) -> Result<crate::types::ExecutionOutcome, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    /// Execute one exact, already-authorized native command. This must not
    /// retry: a transport loss after invocation is reported as `Unknown`.
    async fn execute(
        &self,
        command: NativeCommand,
    ) -> Result<crate::types::ExecutionOutcome, AdapterError>;

    /// Resolve an exact native approval after validating the native guard.
    async fn resolve_approval(
        &self,
        _request: &ApprovalRequest,
        _decision: Decision,
    ) -> Result<crate::types::ExecutionOutcome, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    /// Answer an exact native question after validating the native guard.
    async fn answer_question(
        &self,
        _request: &QuestionRequest,
        _answer: QuestionAnswer,
    ) -> Result<crate::types::ExecutionOutcome, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn open_attachment(
        &self,
        _session: &NativeSessionId,
        _reference: &crate::NativeAttachmentRef,
    ) -> Result<SourceAttachment, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn pull_attachment(
        &self,
        _handle: &str,
        _offset: u64,
        _max_bytes: u32,
    ) -> Result<SourceAttachmentChunk, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn close_attachment(&self, _handle: &str, _cancel: bool) -> Result<(), AdapterError> {
        Err(AdapterError::Unsupported)
    }

    /// Read the Source's composer `/` command and skill catalog for one Agent
    /// instance (`session` is `None` for the instance-wide catalog).
    ///
    /// A Source that cannot prove a catalog returns [`AdapterError::Unsupported`]
    /// so the Host advertises `HostCapabilities.composer_commands = false`
    /// instead of fabricating entries.
    async fn composer_commands(
        &self,
        _session: Option<&NativeSessionId>,
    ) -> Result<Vec<ComposerCommand>, AdapterError> {
        Err(AdapterError::Unsupported)
    }
}

/// Events for one attached watch. Dropping the receiver detaches the watch.
pub struct WatchStream {
    /// Source cut established by opening this watch.
    pub baseline: Option<HistoryCursor>,
    pub events: mpsc::Receiver<SourceEvent>,
}

/// Parameters for creating one session on a selected instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateRequest {
    /// Client-minted identity for correlating the accepted creation.
    pub request_id: String,
    /// Existing identity already authorized for this source instance.
    pub preferred_session: Option<NativeSessionId>,
    pub cwd: Option<String>,
    pub workspace: Option<String>,
    pub preset: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedSession {
    pub native_id: NativeSessionId,
    pub title: String,
    pub warning: Option<crate::LifecycleWarning>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelCatalog {
    pub groups: Vec<ModelGroup>,
    #[serde(default)]
    pub default_selection: Option<crate::ModelChoice>,
    #[serde(default)]
    pub failures: Vec<ModelProviderFailure>,
    #[serde(default)]
    pub effect_scope: Option<String>,
}

/// Only public provider facts cross the adapter boundary. Diagnostics can
/// contain private connection details and are never returned with a catalog.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelProviderFailure {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelGroup {
    pub id: String,
    pub name: String,
    pub models: Vec<ModelOption>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("transport failed: {0}")]
    Transport(String),
    #[error("protocol violation: {0}")]
    Protocol(String),
    #[error("source response exceeds the transport budget")]
    ResponseTooLarge,
    #[error("source authorization failed")]
    Unauthorized,
    #[error("source does not support this operation")]
    Unsupported,
    #[error("create preflight could not find the workspace")]
    CreateWorkspaceNotFound,
    #[error("create preflight could not find the agent preset")]
    CreatePresetNotFound,
    /// The source rejected a request before invoking it with a known rejection
    /// class; callers must treat it as definite rather than uncertain.
    #[error("source rejected the request")]
    Rejected(RejectCode),
    #[error("source rejected attachment: {0}")]
    AttachmentRejected(String),
    #[error("adapter failed: {0}")]
    Internal(String),
}

/// Default capability advertisement for sources that expose only observation.
pub fn observation_only() -> CapabilitySet {
    use crate::types::OperationKind::*;
    [ListSessions, ReadHistory, ReadState, ReadModel, Watch]
        .into_iter()
        .collect()
}

pub fn complete_page(sessions: Vec<SessionSummary>) -> SessionPage {
    SessionPage {
        sessions,
        next_cursor: None,
        completeness: Completeness::Complete,
    }
}
