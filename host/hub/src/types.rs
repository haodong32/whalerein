//! Shared Host vocabulary: authorities, rights, routing identities and source
//! operation types.
//!
//! Public identifiers are opaque. They never encode an OS path, display name,
//! endpoint or native session identifier. Native identifiers stay inside the
//! adapter and the operational store.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Routed-source wire protocol shipped with this Hub.
pub const CURRENT_PROTOCOL_VERSION: u32 = whalerein_proto::PROTOCOL_VERSION;

/// Approval digest domain for public approval/session identifiers.
pub const APPROVAL_DIGEST_DOMAIN: &str = "whalerein/v2/approval";

/// Opaque service authority. A Cloud account/workspace pair and a Standalone
/// installation produce different authorities; switching never reuses state.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AuthorityId(String);

impl AuthorityId {
    pub fn parse(value: impl Into<String>) -> Result<Self, ValueError> {
        let value = value.into();
        if value.is_empty() || value.len() > 128 {
            return Err(ValueError::new("authority id must be 1..=128 bytes"));
        }
        if !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_' | b'.' | b'/'))
        {
            return Err(ValueError::new("authority id has unsupported characters"));
        }
        Ok(Self(value))
    }

    /// Cloud authority bound to the server-issued account and workspace.
    pub fn cloud(account: &str, workspace: &str) -> Result<Self, ValueError> {
        if account.is_empty() || workspace.is_empty() {
            return Err(ValueError::new(
                "cloud authority requires account and workspace",
            ));
        }
        Self::parse(format!("cloud:{account}:{workspace}"))
    }

    /// Standalone authority bound to the local installation identity.
    pub fn standalone(installation: &str) -> Result<Self, ValueError> {
        if installation.is_empty() {
            return Err(ValueError::new(
                "standalone authority requires an installation id",
            ));
        }
        Self::parse(format!("standalone:{installation}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AuthorityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceMode {
    Cloud,
    Standalone,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ValueError {
    message: String,
}

impl ValueError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// One device (or client installation) known to an authority.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeviceId(String);

impl DeviceId {
    pub fn parse(value: impl Into<String>) -> Result<Self, ValueError> {
        let value = value.into();
        // One contract for every Device identity: the shared routing validator
        // that Access, Cloud and the clients enforce (200 bytes, printable
        // ASCII, channel and path safe). Accepting a wider or narrower alphabet
        // here would let the Hub address a Device Access refuses.
        whalerein_proto::validate_id(whalerein_proto::IdKind::Device, &value)
            .map_err(|error| ValueError::new(error.message()))?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Device rights owned by the Host grant, independent of source capability.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rights {
    pub read: bool,
    pub watch: bool,
    pub command: bool,
    pub approve: bool,
    pub attach: bool,
}

impl Rights {
    pub const NONE: Self = Self {
        read: false,
        watch: false,
        command: false,
        approve: false,
        attach: false,
    };

    pub const FULL: Self = Self {
        read: true,
        watch: true,
        command: true,
        approve: true,
        attach: true,
    };

    pub fn allows(self, right: Right) -> bool {
        match right {
            Right::Read => self.read,
            Right::Watch => self.watch,
            Right::Command => self.command,
            Right::Approve => self.approve,
            Right::Attach => self.attach,
        }
    }

    pub fn intersect(self, other: Self) -> Self {
        Self {
            read: self.read && other.read,
            watch: self.watch && other.watch,
            command: self.command && other.command,
            approve: self.approve && other.approve,
            attach: self.attach && other.attach,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Right {
    Read,
    Watch,
    Command,
    Approve,
    Attach,
}

/// Every Host operation is classified before it can be dispatched. Unknown
/// operations stay denied.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OperationKind {
    ListInstances,
    ListSessions,
    CreateSession,
    ReadHistory,
    ReadMessageReply,
    ReadState,
    Wait,
    ReadModel,
    Watch,
    Send,
    Interrupt,
    Fork,
    ListModels,
    SetModel,
    Approve,
    AnswerQuestion,
    QueueList,
    QueueEdit,
    QueueRemove,
    QueuePromote,
    AttachmentOpen,
    AttachmentPull,
    AttachmentClose,
    /// The Source exposes a composer `/` command and skill catalog.
    ListComposerCommands,
    Unknown(String),
}

impl OperationKind {
    /// Whether a confirmed result for this operation is durable control state
    /// that recovery, lifecycle receipts or command receipts require.
    ///
    /// Query and read kinds can carry conversation pages, queue text,
    /// attachment bytes or other source content. Their results are operational
    /// traffic only: they are returned to the immediate caller and re-read on a
    /// safe retry instead of being written to the journal.
    pub fn persists_result(&self) -> bool {
        match self {
            Self::CreateSession
            | Self::Fork
            | Self::Send
            | Self::Interrupt
            | Self::SetModel
            | Self::Approve
            | Self::AnswerQuestion
            | Self::QueueEdit
            | Self::QueueRemove
            | Self::QueuePromote
            | Self::AttachmentOpen
            | Self::AttachmentClose => true,
            Self::ListInstances
            | Self::ListSessions
            | Self::ReadHistory
            | Self::ReadMessageReply
            | Self::ReadState
            | Self::Wait
            | Self::ReadModel
            | Self::Watch
            | Self::ListModels
            | Self::QueueList
            | Self::AttachmentPull
            | Self::ListComposerCommands
            | Self::Unknown(_) => false,
        }
    }

    pub fn required_right(&self) -> Option<Right> {
        match self {
            Self::ListInstances
            | Self::ListSessions
            | Self::ReadHistory
            | Self::ReadMessageReply
            | Self::ReadState
            | Self::Wait
            | Self::ReadModel => Some(Right::Read),
            Self::CreateSession => Some(Right::Command),
            Self::Watch => Some(Right::Watch),
            Self::Send
            | Self::Interrupt
            | Self::Fork
            | Self::SetModel
            | Self::QueueEdit
            | Self::QueueRemove
            | Self::QueuePromote => Some(Right::Command),
            Self::ListModels | Self::QueueList | Self::ListComposerCommands => Some(Right::Read),
            Self::Approve | Self::AnswerQuestion => Some(Right::Approve),
            Self::AttachmentOpen | Self::AttachmentPull | Self::AttachmentClose => {
                Some(Right::Attach)
            }
            Self::Unknown(_) => None,
        }
    }

    pub fn wire_code(&self) -> &str {
        match self {
            Self::ListInstances => "list_instances",
            Self::ListSessions => "list_sessions",
            Self::CreateSession => "create_session",
            Self::ReadHistory => "read_history",
            Self::ReadMessageReply => "read_message_reply",
            Self::ReadState => "read_state",
            Self::Wait => "wait",
            Self::ReadModel => "read_model",
            Self::Watch => "watch",
            Self::Send => "send",
            Self::Interrupt => "interrupt",
            Self::Fork => "fork",
            Self::ListModels => "list_models",
            Self::SetModel => "set_model",
            Self::Approve => "approve",
            Self::AnswerQuestion => "answer_question",
            Self::QueueList => "queue_list",
            Self::QueueEdit => "queue_edit",
            Self::QueueRemove => "queue_remove",
            Self::QueuePromote => "queue_promote",
            Self::AttachmentOpen => "attachment_open",
            Self::AttachmentPull => "attachment_pull",
            Self::AttachmentClose => "attachment_close",
            Self::ListComposerCommands => "list_composer_commands",
            Self::Unknown(value) => value.as_str(),
        }
    }
}

/// Wire codes of operation kinds allowed to persist a confirmed result.
///
/// Mirror of [`OperationKind::persists_result`] for raw journal rows and
/// migrations. Keep the two in sync; the unit test below pins the pairing.
pub const DURABLE_RESULT_KINDS: &[&str] = &[
    "create_session",
    "fork",
    "send",
    "interrupt",
    "set_model",
    "approve",
    "answer_question",
    "queue_edit",
    "queue_remove",
    "queue_promote",
    "attachment_open",
    "attachment_close",
];

/// Whether a persisted journal row's kind may carry a durable result.
pub fn durable_result_kind(kind: &str) -> bool {
    DURABLE_RESULT_KINDS.contains(&kind)
}

pub type CapabilitySet = BTreeSet<OperationKind>;

/// Durable registration identity and its current runtime incarnation are
/// separate facts. A new process gets a new incarnation under the same
/// registration only when the adapter proves continuity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceIdentity {
    pub product_key: String,
    pub registration: String,
    pub incarnation: String,
    pub label: String,
    pub store: StoreKind,
}

impl InstanceIdentity {
    pub fn same_incarnation(&self, other: &Self) -> bool {
        self.registration == other.registration
            && self.incarnation == other.incarnation
            && self.product_key == other.product_key
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StoreKind {
    /// Managed instance with its own session store.
    Isolated,
    /// External endpoint that can expose a shared store. A wider read scope
    /// requires store consent. When `opt_in` is set, checking this Agent is
    /// the owner's per-Agent consent to read from its configured store.
    Shared { store_id: String, opt_in: bool },
}

/// Whether a session's membership in the checked scope is proved by source
/// evidence. Visibility alone, or a known ID, is not proof.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeProof {
    pub store_id: Option<String>,
    pub proved_membership: bool,
    pub evidence: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NativeSessionId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NativeTurnId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub native_id: NativeSessionId,
    pub title: String,
    pub cwd: Option<String>,
    pub updated_at_unix_ms: i64,
    pub scope: ScopeProof,
    /// True when the adapter can prove that this exact runtime can perform
    /// mutations on the session. Inventory alone never grants mutation.
    pub verified_target: bool,
    /// True when the session currently has an active turn running.
    #[serde(default)]
    pub running: bool,
    /// Number of queued follow-up prompts waiting on this session.
    #[serde(default)]
    pub queued_prompts: u32,
    /// True when the source's own default listing hides this session. It stays
    /// in the inventory so the client can offer an archived view.
    #[serde(default)]
    pub archived: bool,
    /// True when the source reports an open user question or pending approval
    /// on this session even before any client has attached a live watch.
    #[serde(default)]
    pub needs_confirmation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Completeness {
    /// The final page for one scope and generation.
    Complete,
    /// The page is a partial view; membership may not be replaced.
    Partial,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionPage {
    pub sessions: Vec<SessionSummary>,
    pub next_cursor: Option<String>,
    pub completeness: Completeness,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCursor(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryMessage {
    pub message_id: String,
    /// Native live attempt proven to have committed this exact message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_attempt: Option<String>,
    /// RFC v1 submission identity that produced this committed message.
    /// Adapters preserve it from the wire; only user messages project it to
    /// clients as `ConversationMessage.delivery_id` (Core reconciles optimistic
    /// and carried sends by it). Optional and additive for stored/old rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    pub role: String,
    /// The source's durable authoring time. Older records can omit it.
    #[serde(default)]
    pub authored_at_unix_ms: i64,
    /// Plain fallback used by adapters that only expose text.
    pub text: String,
    /// Ordered rich blocks. When empty, consumers project `text` as one block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<HistoryBlock>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HistoryBlock {
    Text { text: String },
    Reasoning { text: String },
    ToolActivity(ToolActivity),
    Notice(NoticeContent),
    Attachment(AttachmentContent),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolQuestionPrompt {
    pub id: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolActivity {
    pub call_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stages: Vec<ToolStage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub result: Vec<ToolResultPart>,
    pub outcome: ToolOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_code: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<ToolQuestionPrompt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStage {
    Preparation,
    Execution,
    Progress,
    Settlement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    Unspecified,
    Succeeded,
    Failed,
    Interrupted,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultPart {
    Text { text: String },
    Attachment(AttachmentContent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeCategory {
    Unspecified,
    Retry,
    MaxOutput,
    Compaction,
    Command,
    Context,
    Omission,
    UnsupportedContent,
    Turn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeState {
    Unspecified,
    Scheduled,
    Started,
    Cancelled,
    Completed,
    Failed,
    Reached,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeContent {
    pub category: NoticeCategory,
    pub state: NoticeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentContent {
    pub media_type: String,
    pub name: String,
    pub size: u64,
    pub available: bool,
    pub native: Option<NativeAttachmentRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeAttachmentRef {
    pub attachment_id: String,
    pub media_type: String,
    /// Intrinsic image width. Required by DSH `readImageFile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Intrinsic image height. Required by DSH `readImageFile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Exact stored byte length. Required by DSH image and file reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    /// Sanitized display name. Required by DSH file reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub messages: Vec<HistoryMessage>,
    /// Source head at this read's fixed cut, distinct from the older-page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_cursor: Option<HistoryCursor>,
    pub next_cursor: Option<HistoryCursor>,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeState {
    pub session: NativeSessionId,
    pub phase: String,
    pub turn: Option<NativeTurnId>,
    pub selected_model: Option<String>,
    pub selected_effort: Option<String>,
    /// Sources that can distinguish recorded, pending and default choices
    /// report the projection separately from the effective runtime label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_read: Option<SessionModel>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitState {
    pub active: bool,
    pub running: bool,
    pub queue_available: bool,
    pub pending_input: Vec<WaitInput>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitInput {
    Approval,
    Question,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    Idle,
    InputRequired,
    Timeout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitObservation {
    pub reason: WaitReason,
    pub state: WaitState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interests {
    pub conversation: bool,
    pub questions: bool,
    pub approvals: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub native_id: String,
    pub session: NativeSessionId,
    pub turn: Option<NativeTurnId>,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    /// Native guard checked at native resolution. Never forwarded publicly.
    pub native_guard: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub native_id: String,
    pub session: NativeSessionId,
    pub turn: Option<NativeTurnId>,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    pub allows_free_text: bool,
    pub answers: Option<usize>,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub native_guard: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Decision {
    Approve,
    Reject,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub selected: Vec<String>,
    pub free_text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueSnapshot {
    pub available: bool,
    pub running: bool,
    pub entries: Vec<QueueEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub native_id: String,
    /// Correlates a pending occurrence with its source receipt without conveying mutation authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_id: Option<String>,
    pub position: u32,
    pub text: String,
    #[serde(default)]
    pub placement: QueuePlacement,
    #[serde(default)]
    pub actions: Vec<QueueAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<HistoryBlock>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuePlacement {
    #[default]
    Unspecified,
    Queued,
    Steering,
    Context,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueAction {
    Edit,
    Remove,
    Promote,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputImage {
    pub media_type: String,
    pub name: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryMode {
    StartIfIdle,
    EnqueueAfterRun,
    Steer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnInput {
    Text(String),
    WithImages {
        text: String,
        images: Vec<InputImage>,
    },
    Deliver {
        text: String,
        images: Vec<InputImage>,
        mode: DeliveryMode,
    },
    Steer {
        turn: NativeTurnId,
        text: String,
    },
    /// One fully resolved prompt: text, inline images, Host-staged local files
    /// and Host-side path references. This is the shape the current
    /// `SendMessage` path produces; the older variants stay for deterministic
    /// scenario and synthetic backends.
    Content {
        text: String,
        images: Vec<InputImage>,
        files: Vec<StagedFile>,
        remote_refs: Vec<RemotePathRef>,
        mode: DeliveryMode,
    },
}

/// Kind of one Host-side path reference carried by a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemotePathKind {
    File,
    Directory,
}

/// One canonical Host path the Agent may read directly. The bytes never travel
/// through the relay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePathRef {
    pub path: String,
    pub kind: RemotePathKind,
}

/// One local file the Host decrypted or received inline and staged for the
/// Agent. `path` is an absolute Host path inside the session staging
/// directory; it is deleted on session close and on the startup sweep.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedFile {
    pub path: String,
    pub media_type: String,
    pub name: String,
}

/// Kind of one composer slash completion entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComposerCommandKind {
    Command,
    Skill,
}

/// One slash command or skill a Source exposes for `/` completion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposerCommand {
    /// Stable Source-owned identity of this command or skill.
    pub id: String,
    /// Trigger token without the leading slash.
    pub trigger_name: String,
    pub description: String,
    pub kind: ComposerCommandKind,
    /// A zero-argument command that runs immediately when selected.
    pub instant: bool,
}

/// Source-specific command after the Host resolved the public session and the
/// exact target instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NativeCommand {
    Send {
        request_id: String,
        session: NativeSessionId,
        input: TurnInput,
    },
    Interrupt {
        session: NativeSessionId,
        turn: Option<NativeTurnId>,
    },
    /// A confirmed fork must return the child's exact native session ID in
    /// `Receipt::native_receipt` so the Hub can register and route to it.
    Fork {
        session: NativeSessionId,
        from_turn: Option<NativeTurnId>,
    },
    SetModel {
        session: NativeSessionId,
        model: String,
        effort: Option<String>,
    },
    QueueList {
        session: NativeSessionId,
    },
    QueueEdit {
        session: NativeSessionId,
        item: String,
        text: String,
    },
    QueueRemove {
        session: NativeSessionId,
        item: String,
    },
    QueuePromote {
        session: NativeSessionId,
        item: String,
    },
    AttachmentOpen {
        session: NativeSessionId,
        attachment: String,
    },
    AttachmentPull {
        handle: String,
        offset: u64,
        len: u32,
    },
    AttachmentClose {
        handle: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModel {
    pub pending: Option<ModelChoice>,
    pub last_used: Option<ModelChoice>,
    pub default_selection: Option<ModelChoice>,
    #[serde(default)]
    pub default_is_fallback: bool,
    pub next: Option<ModelChoice>,
    #[serde(default)]
    pub pending_known: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionReceipt {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    pub effect_scope: String,
    pub default_persistence: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleWarning {
    WorkspaceAttachFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub native_receipt: String,
    /// Native identity of the message this command produced, when the source
    /// can prove it. Omitted for commands that do not create a message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Source locator for the same message. The exact-history read uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_locator: Option<String>,
    /// Content projection that owns the message identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projection_id: Option<String>,
    /// Selection proven at the mutation boundary, before another caller can
    /// change the effective model. Recovery carries this same evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<Box<ModelSelectionReceipt>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_warning: Option<LifecycleWarning>,
}

impl Receipt {
    pub fn new(native_receipt: impl Into<String>) -> Self {
        Self {
            native_receipt: native_receipt.into(),
            message_id: None,
            source_locator: None,
            projection_id: None,
            model_selection: None,
            lifecycle_warning: None,
        }
    }

    pub fn with_message(
        mut self,
        message_id: impl Into<String>,
        source_locator: impl Into<String>,
        projection_id: impl Into<String>,
    ) -> Self {
        self.message_id = Some(message_id.into());
        self.source_locator = Some(source_locator.into());
        self.projection_id = Some(projection_id.into());
        self
    }
}

/// Evidence a source can return for one submitted message. The Hub never
/// fabricates a committed identity: a missing or ambiguous answer is Uncertain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MessageReplyEvidence {
    Pending,
    Committed {
        message_id: String,
        source_locator: String,
        projection_id: String,
    },
    InputRequired {
        kinds: Vec<MessageInputKind>,
    },
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageInputKind {
    Approval,
    Question,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionOutcome {
    /// The source accepted the exact invocation. Completion still arrives as
    /// committed history or a typed event.
    Confirmed(Receipt),
    /// The source proved the operation did not happen.
    Rejected { code: RejectCode, detail: String },
    /// The operation may have executed; never resubmit it automatically.
    Unknown { detail: String },
}

impl ExecutionOutcome {
    pub fn is_confirmed(&self) -> bool {
        matches!(self, Self::Confirmed(_))
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RejectCode {
    Unsupported,
    ScopeDenied,
    StaleTarget,
    Busy,
    Conflict,
    Expired,
    NotFound,
    ProtocolMismatch,
    InvalidRequest,
    PayloadTooLarge,
    Internal,
}

impl RejectCode {
    pub fn wire_code(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::ScopeDenied => "scope_denied",
            Self::StaleTarget => "stale_target",
            Self::Busy => "busy",
            Self::Conflict => "conflict",
            Self::Expired => "expired",
            Self::NotFound => "not_found",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::InvalidRequest => "invalid_request",
            Self::PayloadTooLarge => "payload_too_large",
            Self::Internal => "internal",
        }
    }
}

/// Typed source events consumed by the Host and reduced into routed updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveBlockKind {
    Text,
    Reasoning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveUpdate {
    Started {
        turn: u32,
        step: u32,
    },
    Delta {
        block_id: String,
        kind: LiveBlockKind,
        text: String,
    },
    Reset {
        block_id: String,
        kind: LiveBlockKind,
        text: String,
    },
    Ended {
        committed: bool,
        committed_seq: Option<i64>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceEvent {
    SessionUpserted(SessionSummary),
    SessionWithdrawn {
        native_id: NativeSessionId,
    },
    HistoryBatch {
        session: NativeSessionId,
        from: Option<HistoryCursor>,
        messages: Vec<HistoryMessage>,
        cursor: HistoryCursor,
    },
    /// The view or cursor is no longer valid; request a fresh baseline.
    HistoryReset {
        session: NativeSessionId,
        reason: String,
    },
    ApprovalRequested(ApprovalRequest),
    ApprovalResolved {
        native_id: String,
    },
    QuestionRequested(QuestionRequest),
    QuestionResolved {
        native_id: String,
    },
    QuestionsChanged {
        session: NativeSessionId,
    },
    QueueChanged {
        session: NativeSessionId,
        entries: Vec<QueueEntry>,
    },
    /// Authoritative session run-phase transition from the Source (e.g.
    /// `turn/start` -> running, `turn/end` -> idle).
    RunPhaseChanged {
        session: NativeSessionId,
        running: bool,
    },
    /// Provisional live output. It never advances committed history.
    Live {
        session: NativeSessionId,
        attempt: String,
        update: LiveUpdate,
    },
    /// A scoped gap: committed history was missed for this instance only.
    Gap {
        scope: String,
        reason: String,
    },
}

/// Connection-wide session activity event emitted by an adapter's O(1)
/// background activity stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivityEvent {
    /// A session entered or left its active turn.
    RunPhaseChanged {
        session: NativeSessionId,
        running: bool,
    },
    /// A session finished a turn with its authoritative committed outcome.
    TurnEnded {
        session: NativeSessionId,
        committed: bool,
    },
    /// Pending approvals or questions changed for one session.
    AttentionChanged { session: NativeSessionId },
    /// Pending approvals or questions changed for an unidentified session.
    AttentionChangedAll,
    /// One session was withdrawn from the live instance.
    SessionWithdrawn { session: NativeSessionId },
    /// Activity events were dropped or interrupted; re-baseline the instance.
    Gap { reason: String },
}

/// Public (Hub-issued) identifiers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PublicSessionId(String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PublicApprovalId(String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PublicQuestionId(String);

macro_rules! public_id {
    ($name:ident) => {
        impl $name {
            pub fn from_hex(value: impl Into<String>) -> Result<Self, ValueError> {
                let value = value.into();
                if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(ValueError::new("public id must be 32 hex characters"));
                }
                Ok(Self(value.to_ascii_lowercase()))
            }

            pub fn generate() -> Self {
                let mut bytes = [0u8; 16];
                crate::util::fill_random(&mut bytes);
                Self(hex::encode(bytes))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

public_id!(PublicSessionId);
public_id!(PublicApprovalId);
public_id!(PublicQuestionId);

/// Digest shown to devices for an approval. Computed over public identifiers and
/// the reviewed facts only. Native guards stay adapter-private.
#[allow(clippy::too_many_arguments)]
pub fn approval_digest_v2(
    approval_id: &str,
    session_id: &str,
    tool_name: &str,
    call_id: &str,
    reason: &str,
    review_action: &str,
    review_target: &str,
    review_impact: &str,
    review_availability: &str,
    version: i64,
    expires_at_unix_ms: i64,
) -> [u8; 32] {
    let availability = match review_availability {
        "complete" | "incomplete" => review_availability,
        _ => "unavailable",
    };
    let canonical = format!(
        "{APPROVAL_DIGEST_DOMAIN}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{version}|{expires_at_unix_ms}",
        escape_field(approval_id),
        escape_field(session_id),
        escape_field(tool_name),
        escape_field(call_id),
        escape_field(reason),
        escape_field(review_action),
        escape_field(review_target),
        escape_field(review_impact),
        escape_field(availability),
    );
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    hasher.finalize().into()
}

fn escape_field(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\|"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn digest_hex(digest: &[u8; 32]) -> String {
    hex::encode(digest)
}

/// Incremented whenever the owner changes the checked set for an instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct VisibilityGeneration(pub u64);

impl VisibilityGeneration {
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_receipt_identity_is_optional_in_adapter_snapshots() {
        let old = serde_json::json!({"native_id": "item", "position": 0, "text": ""});
        let mut entry: QueueEntry = serde_json::from_value(old).unwrap();
        assert!(!serde_json::to_value(&entry)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("delivery_id"));
        entry.delivery_id = Some("receipt".into());
        let encoded = serde_json::to_value(&entry).unwrap();
        assert_eq!(encoded["delivery_id"], "receipt");
        assert_eq!(
            serde_json::from_value::<QueueEntry>(encoded).unwrap(),
            entry
        );
    }

    #[test]
    fn unknown_operation_is_denied() {
        assert!(OperationKind::Unknown("future_op".into())
            .required_right()
            .is_none());
        assert_eq!(OperationKind::Send.required_right(), Some(Right::Command));
        assert_eq!(
            OperationKind::ListInstances.required_right(),
            Some(Right::Read)
        );
    }

    #[test]
    fn rights_intersection_is_strict() {
        let limited = Rights {
            read: true,
            ..Rights::NONE
        };
        assert!(limited.intersect(Rights::FULL).allows(Right::Read));
        assert!(!limited.intersect(Rights::FULL).allows(Right::Command));
    }

    #[test]
    fn public_ids_are_opaque_and_fixed_length() {
        let id = PublicSessionId::generate();
        assert_eq!(id.as_str().len(), 32);
        assert!(PublicSessionId::from_hex(id.as_str()).is_ok());
        assert!(PublicSessionId::from_hex("zz").is_err());
    }

    #[test]
    fn approval_digest_escapes_boundaries() {
        let base = approval_digest_v2("a", "s", "bash", "c", "r", "", "", "", "", 1, 99);
        let piped = approval_digest_v2("a", "s", "bash|c", "c", "r", "", "", "", "", 1, 99);
        assert_ne!(base, piped);
        // Moving the boundary must change the digest.
        let moved = approval_digest_v2("a", "s", "bash", "c|r", "", "", "", "", "", 1, 99);
        assert_ne!(base, moved);
    }

    #[test]
    fn authority_rejects_secrets_and_paths() {
        assert!(AuthorityId::parse("cloud:acct:ws").is_ok());
        assert!(AuthorityId::parse("").is_err());
        assert!(AuthorityId::parse("cloud:acct:ws\n").is_err());
    }

    #[test]
    fn authority_constructors_reject_empty_parts() {
        assert!(AuthorityId::cloud("", "ws").is_err());
        assert!(AuthorityId::cloud("acct", "").is_err());
        assert!(AuthorityId::standalone("").is_err());
        assert_eq!(
            AuthorityId::cloud("acct", "ws").expect("cloud").as_str(),
            "cloud:acct:ws"
        );
        assert_eq!(
            AuthorityId::standalone("local")
                .expect("standalone")
                .to_string(),
            "standalone:local"
        );
    }

    #[test]
    fn device_identity_is_bounded_and_displayed() {
        assert!(DeviceId::parse("").is_err());
        assert!(DeviceId::parse("x".repeat(200)).is_ok());
        assert!(DeviceId::parse("x".repeat(201)).is_err());
        // The Hub admits exactly the shared Device contract, so a value Access
        // would refuse can never become a local grant: channel delimiters, the
        // AAD separator, path traversal and control characters are rejected,
        // while path punctuation and ":" remain Device-safe.
        for valid in [
            "device:1",
            "studio.mac",
            "team?mac",
            "team%20mac",
            "team&mac",
        ] {
            DeviceId::parse(valid).unwrap_or_else(|error| panic!("{valid:?}: {error}"));
        }
        for invalid in [
            "device|1",
            "device/1",
            "device#1",
            "device+1",
            "device*1",
            r"device\1",
            ".",
            "..",
            "device id",
        ] {
            assert!(DeviceId::parse(invalid).is_err(), "accepted {invalid:?}");
        }
        let device = DeviceId::parse("phone").expect("device");
        assert_eq!(device.as_str(), "phone");
        assert_eq!(device.to_string(), "phone");
    }

    #[test]
    fn operation_kinds_have_stable_wire_codes_and_rights() {
        let expected = [
            (OperationKind::ListInstances, "list_instances"),
            (OperationKind::ListSessions, "list_sessions"),
            (OperationKind::ReadHistory, "read_history"),
            (OperationKind::ReadMessageReply, "read_message_reply"),
            (OperationKind::ReadState, "read_state"),
            (OperationKind::ReadModel, "read_model"),
            (OperationKind::Watch, "watch"),
            (OperationKind::Send, "send"),
            (OperationKind::Interrupt, "interrupt"),
            (OperationKind::Fork, "fork"),
            (OperationKind::ListModels, "list_models"),
            (OperationKind::SetModel, "set_model"),
            (OperationKind::Approve, "approve"),
            (OperationKind::AnswerQuestion, "answer_question"),
            (OperationKind::QueueList, "queue_list"),
            (OperationKind::QueueEdit, "queue_edit"),
            (OperationKind::QueueRemove, "queue_remove"),
            (OperationKind::QueuePromote, "queue_promote"),
            (OperationKind::AttachmentOpen, "attachment_open"),
            (OperationKind::AttachmentPull, "attachment_pull"),
            (OperationKind::AttachmentClose, "attachment_close"),
            (
                OperationKind::ListComposerCommands,
                "list_composer_commands",
            ),
        ];
        for (kind, code) in expected {
            assert_eq!(kind.wire_code(), code);
            assert!(kind.required_right().is_some());
        }
        assert_eq!(OperationKind::Watch.required_right(), Some(Right::Watch));
        assert_eq!(
            OperationKind::Approve.required_right(),
            Some(Right::Approve)
        );
        assert_eq!(
            OperationKind::Unknown("custom".into()).wire_code(),
            "custom"
        );
    }

    #[test]
    fn durable_result_allowlist_matches_operation_kinds() {
        let durable = [
            OperationKind::CreateSession,
            OperationKind::Fork,
            OperationKind::Send,
            OperationKind::Interrupt,
            OperationKind::SetModel,
            OperationKind::Approve,
            OperationKind::AnswerQuestion,
            OperationKind::QueueEdit,
            OperationKind::QueueRemove,
            OperationKind::QueuePromote,
            OperationKind::AttachmentOpen,
            OperationKind::AttachmentClose,
        ];
        let queries = [
            OperationKind::ListInstances,
            OperationKind::ListSessions,
            OperationKind::ReadHistory,
            OperationKind::ReadMessageReply,
            OperationKind::ReadState,
            OperationKind::Wait,
            OperationKind::ReadModel,
            OperationKind::Watch,
            OperationKind::ListModels,
            OperationKind::QueueList,
            OperationKind::AttachmentPull,
            OperationKind::ListComposerCommands,
            OperationKind::Unknown("future_operation".into()),
        ];
        for kind in durable {
            assert!(kind.persists_result(), "{kind:?} must persist its result");
            assert!(
                durable_result_kind(kind.wire_code()),
                "{} missing from the raw journal allowlist",
                kind.wire_code()
            );
        }
        for kind in queries {
            assert!(
                !kind.persists_result(),
                "{kind:?} must not persist content-bearing query results"
            );
            assert!(
                !durable_result_kind(kind.wire_code()),
                "{} must not persist a raw journal result",
                kind.wire_code()
            );
        }
        assert_eq!(DURABLE_RESULT_KINDS.len(), 12);
    }

    #[test]
    fn identities_and_outcomes_have_small_helpers() {
        let identity = InstanceIdentity {
            product_key: "p".into(),
            registration: "r".into(),
            incarnation: "i".into(),
            label: "l".into(),
            store: StoreKind::Isolated,
        };
        assert!(identity.same_incarnation(&identity.clone()));
        let confirmed = ExecutionOutcome::Confirmed(Receipt::new("ok"));
        assert!(confirmed.is_confirmed());
        assert!(!confirmed.is_unknown());
        let unknown = ExecutionOutcome::Unknown { detail: "?".into() };
        assert!(unknown.is_unknown());
        assert_eq!(RejectCode::Unsupported.wire_code(), "unsupported");
        assert_eq!(RejectCode::ScopeDenied.wire_code(), "scope_denied");
        assert_eq!(RejectCode::StaleTarget.wire_code(), "stale_target");
        assert_eq!(RejectCode::Busy.wire_code(), "busy");
        assert_eq!(RejectCode::Conflict.wire_code(), "conflict");
        assert_eq!(RejectCode::Expired.wire_code(), "expired");
        assert_eq!(RejectCode::NotFound.wire_code(), "not_found");
        assert_eq!(
            RejectCode::ProtocolMismatch.wire_code(),
            "protocol_mismatch"
        );
        assert_eq!(RejectCode::InvalidRequest.wire_code(), "invalid_request");
        assert_eq!(RejectCode::Internal.wire_code(), "internal");
        assert_eq!(VisibilityGeneration(1).next(), VisibilityGeneration(2));
    }

    #[test]
    fn digest_escaping_covers_backslashes_and_public_id_errors() {
        let escaped = approval_digest_v2(r"a\\b", "s", "t", "c", "r", "", "", "", "", 1, 2);
        let plain = approval_digest_v2(r"a\b", "s", "t", "c", "r", "", "", "", "", 1, 2);
        assert_ne!(escaped, plain);
        assert!(PublicSessionId::from_hex("00").is_err());
        assert!(PublicApprovalId::from_hex("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz").is_err());
        let id = PublicQuestionId::generate();
        assert_eq!(id.to_string().len(), 32);
    }
}
