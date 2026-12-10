//! Immutable, serializable view snapshots produced by the projection layer.
//!
//! Every platform shell renders these values directly. They are deliberately
//! flat, content-complete and free of Core or transport types so Swift, Kotlin
//! and the CLI cannot re-derive policy.

use serde::{Deserialize, Serialize};

use crate::app_state::error::AppError;

/// Host-qualified session identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionRef {
    pub host_id: String,
    pub session_id: String,
}

impl SessionRef {
    pub fn new(host_id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            host_id: host_id.into(),
            session_id: session_id.into(),
        }
    }

    pub fn key(&self) -> crate::api::SessionKey {
        crate::api::SessionKey {
            host_id: self.host_id.clone(),
            session_id: self.session_id.clone(),
        }
    }

    pub fn scoped_id(&self) -> String {
        format!("{}/{}", self.host_id, self.session_id)
    }
}

/// Scoped identity of one exact committed message.
///
/// The opaque `source_locator` and `projection_id` are required to reconstruct
/// Core's history reference; the body is always read through Core history.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppMessageReference {
    pub session: SessionRef,
    pub message_id: String,
    pub source_locator: String,
    pub projection_id: String,
}

impl AppMessageReference {
    pub fn to_core(&self) -> Result<crate::history::MessageReference, ()> {
        crate::history::MessageReference::new(
            self.session.key(),
            self.message_id.clone(),
            self.source_locator.clone(),
            self.projection_id.clone(),
        )
        .map_err(|_| ())
    }

    pub fn from_core(reference: &crate::history::MessageReference) -> Self {
        let session = reference.session();
        Self {
            session: SessionRef::new(session.host_id.clone(), session.session_id.clone()),
            message_id: reference.message_id().to_owned(),
            source_locator: reference.source_locator().to_owned(),
            projection_id: reference.projection_id().to_owned(),
        }
    }
}

/// Proof-backed outcome of following one retained send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppSendReply {
    /// No association or settlement evidence yet.
    Pending,
    /// The Source associated the exact submission with a canonical message.
    Committed { reference: AppMessageReference },
    /// The owning active work waits for evidenced input.
    InputRequired {
        /// Stable lowercase kinds: `approval`, `question` or `other`.
        kinds: Vec<String>,
        operation: String,
        session: SessionRef,
    },
    /// Evidence cannot bind the submission to one reply.
    Uncertain,
}

/// One exact history read projected for a settings-level reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppMessageRead {
    pub reference: AppMessageReference,
    /// Canonical message content, when the read succeeded.
    pub message: Option<TimelineItem>,
    /// Stable failure code of the last read attempt.
    pub error: Option<AppError>,
}

/// Cached transcript evidence for cold-launch routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppCachedMessageEvidence {
    pub session: SessionRef,
    pub count: u32,
}

/// Which store snapshot a caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum StoreScope {
    Shell,
    SessionList,
    Conversation,
    SessionManagement,
    Attachments,
    Diagnostics,
    All,
}

/// One store-scoped immutable snapshot.
///
/// Snapshots are carried inline so the FFI lowering stays a plain enum of
/// records; the variant size skew is accepted.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "store", content = "state", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum StoreSnapshot {
    Shell(ShellSnapshot),
    SessionList(SessionListSnapshot),
    Conversation(ConversationSnapshot),
    SessionManagement(SessionManagementSnapshot),
    Attachments(AttachmentsSnapshot),
    Diagnostics(DiagnosticsSnapshot),
    All(AllStoresSnapshot),
}

impl StoreSnapshot {
    /// Store revision carried by this snapshot.
    pub fn revision(&self) -> u64 {
        match self {
            Self::Shell(snapshot) => snapshot.revision,
            Self::SessionList(snapshot) => snapshot.revision,
            Self::Conversation(snapshot) => snapshot.revision,
            Self::SessionManagement(snapshot) => snapshot.revision,
            Self::Attachments(snapshot) => snapshot.revision,
            Self::Diagnostics(snapshot) => snapshot.revision,
            Self::All(_) => 0,
        }
    }

    pub fn scope(&self) -> StoreScope {
        match self {
            Self::Shell(_) => StoreScope::Shell,
            Self::SessionList(_) => StoreScope::SessionList,
            Self::Conversation(_) => StoreScope::Conversation,
            Self::SessionManagement(_) => StoreScope::SessionManagement,
            Self::Attachments(_) => StoreScope::Attachments,
            Self::Diagnostics(_) => StoreScope::Diagnostics,
            Self::All(_) => StoreScope::All,
        }
    }
}

/// Every store in one document. Used by `snapshot(StoreScope::All)` and the
/// CLI `--json` envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AllStoresSnapshot {
    pub shell: ShellSnapshot,
    pub session_list: SessionListSnapshot,
    pub conversation: ConversationSnapshot,
    pub session_management: SessionManagementSnapshot,
    pub attachments: AttachmentsSnapshot,
    pub diagnostics: DiagnosticsSnapshot,
}

/// Coarse load state shared by every store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum LoadStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed,
}

impl LoadStatus {
    pub fn is_ready(self) -> bool {
        self == Self::Ready
    }

    pub fn is_loading(self) -> bool {
        self == Self::Loading
    }
}

/// Delivery mode offered by the composer. The projections use the same three
/// user-facing choices on every platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppDeliveryChoice {
    /// Native queue: run after the current turn.
    Queue,
    /// Start only when the source is idle.
    Send,
    /// Steer the running turn.
    Steer,
}

impl AppDeliveryChoice {
    pub fn core_mode(self) -> crate::api::DeliveryMode {
        match self {
            Self::Queue => crate::api::DeliveryMode::EnqueueAfterRun,
            Self::Send => crate::api::DeliveryMode::StartIfIdle,
            Self::Steer => crate::api::DeliveryMode::Steer,
        }
    }
}

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

/// Pairing/account view of the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AuthState {
    #[default]
    Unknown,
    SignedOut,
    /// Cloud account present, device not yet paired with a Host.
    SignedIn,
    /// Device paired with at least one Host.
    Paired,
}

/// One pending native Cloud sign-in attempt. Only the hosted URL and the
/// attempt identity cross the boundary; PKCE material and the local credential
/// stay in Core's secret store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudAuthAttemptInfo {
    pub url: String,
    pub attempt_id: String,
}

/// The verified Cloud account and workspace bound to this instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudAccountProfile {
    pub account_id: String,
    pub email: String,
    pub issuer: String,
    pub subject: String,
    pub workspace_id: String,
}

/// One Cloud app session visible to the signed-in account. No token is exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudAccountSessionInfo {
    pub session_id: String,
    pub instance_id: String,
    pub expires_at: u64,
    pub state: String,
}

/// One computer in the signed-in account's Cloud directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudDirectoryHostEntry {
    pub host_id: String,
    pub display_name: String,
    pub agent_count: u32,
    pub connected_clients: u32,
    pub summary_observed_at_unix_ms: i64,
    pub summary_stale: bool,
    pub enrolled: bool,
    pub online: bool,
    pub presence: String,
    pub observation: String,
    pub enrollment_state: String,
    pub pairing_eligible: bool,
    pub device_access: String,
}

/// The result of connecting one eligible Cloud computer. The access URL and
/// any device token remain inside Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudConnectOutcome {
    pub operation_id: Option<String>,
    pub host_id: String,
    pub device_id: String,
    pub fingerprint: String,
}

/// Cloud account, sign-in attempt and directory projection.
///
/// The whole Cloud domain lives in `app_state`: shells dispatch
/// [`crate::app_state::AppAction`] cloud intents and render this record. Errors
/// are scoped by the operation that failed so one section can report a problem
/// without hiding the rest of the shell.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudSnapshot {
    /// A Cloud operation is in flight.
    pub loading: bool,
    /// `ios` or `android` for the attempt that started.
    pub platform: String,
    /// Cloud environment the attempt belongs to (`production`, `staging`, ...).
    pub environment: String,
    /// Pending native sign-in attempt, when one exists.
    pub auth_attempt: Option<CloudAuthAttemptInfo>,
    /// Verified account retained by this instance.
    pub account: Option<CloudAccountProfile>,
    /// A local sign-out still needs remote confirmation.
    pub logout_pending: bool,
    /// Identity of the Cloud app session this instance holds.
    pub current_session_id: Option<String>,
    /// Account app sessions, newest first as reported by Cloud.
    pub sessions: Vec<CloudAccountSessionInfo>,
    /// The account's Cloud computer directory.
    pub directory: Vec<CloudDirectoryHostEntry>,
    /// Computer currently being connected through Core.
    pub connecting_host_id: Option<String>,
    /// Result of the last confirmed Cloud computer connection.
    pub last_connect: Option<CloudConnectOutcome>,
    /// Result of the last explicit Cloud Host revocation.
    pub last_revocation_state: Option<String>,
    /// Last Cloud failure, scoped by [`CloudSnapshot::error_scope`].
    pub error: Option<AppError>,
    /// `auth`, `account`, `signout`, `sessions`, `revoke`, `directory` or
    /// `connect`.
    pub error_scope: String,
}

impl CloudSnapshot {
    /// Replace the local account view after a confirmed sign-in or refresh.
    pub fn set_account(&mut self, account: CloudAccountProfile) {
        self.account = Some(account);
        self.logout_pending = false;
        self.error = None;
        self.error_scope.clear();
    }

    /// Apply the locally retained signed-out state.
    pub fn set_signed_out(&mut self, pending: bool) {
        self.account = None;
        self.current_session_id = None;
        self.logout_pending = pending;
        self.sessions.clear();
        self.directory.clear();
        self.connecting_host_id = None;
        self.error = None;
        self.error_scope.clear();
    }
}

/// One confirmed Host prompt awaiting the user's pairing decision.
///
/// `display_name` and `os_family` are the advisory pre-pair directory preview.
/// They are display-only and default to empty when Access cannot answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppPairingPrompt {
    pub host_id: String,
    pub access_url: String,
    /// Normalized lowercase hex fingerprint Core verified in the handshake.
    pub fingerprint: String,
    pub fingerprint_display: String,
    pub display_name: String,
    pub os_family: String,
    /// Unix time in milliseconds after which the prompt is rejected.
    pub expires_at_unix_ms: i64,
}

/// Terminal result of the last Standalone pairing attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppPairingOutcome {
    /// Confirmed Host on success.
    pub host_id: Option<String>,
    /// Stable failure code; `None` on success.
    pub code: Option<String>,
}

/// Pairing section of the shell projection.
///
/// Like Cloud, pairing is a section of the shell rather than a seventh store:
/// the pending prompt carries its decision deadline and the last terminal
/// outcome, so a shell renders the sheet without re-deriving attempt state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PairingSnapshot {
    /// An attempt is in flight, including while a prompt waits for a decision.
    pub loading: bool,
    /// Confirmed Host prompt awaiting approval or rejection.
    pub prompt: Option<AppPairingPrompt>,
    /// Terminal result of the last attempt.
    pub outcome: Option<AppPairingOutcome>,
}

/// One authorized Host row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct HostRow {
    pub host_id: String,
    pub display_name: String,
    pub online: bool,
    pub protocol_version: u32,
    pub agent_count: u32,
    pub summary_stale: bool,
    /// Authoritative device connection state. `None` means the connection was
    /// never opened, which is different from a terminal `offline` snapshot.
    pub connection_state: Option<String>,
    /// Terminal failure code, when Core reported one.
    pub connection_code: Option<String>,
    /// When the connection entered its current state.
    pub connection_since_unix_ms: u64,
}

/// One actionable recovery signal rendered in the shell banner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum RecoverySignal {
    /// Journaled commands still need a reconciled outcome.
    PendingCommands { count: u32 },
    /// The local cache was rebuilt from scratch.
    CacheRebuild { reason: String },
    /// Authorization verification did not complete.
    AuthorizationVerificationPending,
    /// Revocation cleanup needs operator inspection.
    RevocationInspection,
    /// Revoked-identity retention could not be verified.
    RevokedRetentionUnverified,
}

/// Shell snapshot: auth, Hosts, active Host and recovery banner.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ShellSnapshot {
    pub revision: u64,
    pub auth: AuthState,
    pub hosts: Vec<HostRow>,
    pub active_host: Option<String>,
    /// Host persisted by Core as this instance's default.
    pub default_host: Option<String>,
    pub loading: bool,
    pub error: Option<AppError>,
    pub recovery: Vec<RecoverySignal>,
    /// Core service label (`whalerein_cloud` or `standalone`).
    pub service: String,
    pub config_path: String,
    pub data_dir: String,
    pub testing_environment: Option<String>,
    pub instance_id: Option<String>,
    /// Core account state name.
    pub account_state: String,
    pub remote_signout_pending: bool,
    /// Core device access name.
    pub device_access: String,
    /// Result of the last explicit Cloud Host revocation.
    pub last_revocation_state: Option<String>,
    /// Cloud account, sign-in attempt, app sessions and directory.
    pub cloud: CloudSnapshot,
    /// Pending Standalone pairing prompt and the last terminal result.
    pub pairing: PairingSnapshot,
    /// Ambiguous send operations listed from the local journal.
    pub retained_operations: Vec<AppRetainedOperation>,
    /// Durable control commands and an unconsumed Standalone pairing FINISH.
    pub pending_operations: Vec<AppRetainedOperation>,
    /// Cached transcript evidence for the last cold-launch probe.
    pub cached_message: Option<AppCachedMessageEvidence>,
    /// Result of the last exact history read from Settings.
    pub last_read_message: Option<AppMessageRead>,
}

/// One journaled operation projected for recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppRetainedOperation {
    pub operation_id: String,
    /// `send`, `control` or `pairing`.
    pub kind: String,
    pub host_id: Option<String>,
    pub session_id: Option<String>,
    /// Shared recovery status vocabulary.
    pub status: String,
    /// The command receipt, when the journal holds one.
    pub receipt: Option<AppCommandView>,
    /// Proof-backed reply outcome after an explicit retained-send recovery.
    pub reply: Option<AppSendReply>,
    /// Canonical reply content after an explicit read.
    pub content: Option<TimelineItem>,
    /// Stable read-failure code kept separate from the confirmation.
    pub read_error: Option<AppError>,
}

// ---------------------------------------------------------------------------
// Session list
// ---------------------------------------------------------------------------

/// One row of the session switcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionRow {
    pub host_id: String,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
    pub running: bool,
    pub agent_available: bool,
    pub blank: bool,
    pub archived: bool,
    pub queued_prompts: u32,
    pub instance_id: String,
    /// Fork is offered only when the Source advertised it for this session.
    pub can_fork: bool,
}

impl SessionRow {
    pub fn scoped_id(&self) -> String {
        format!("{}/{}", self.host_id, self.session_id)
    }
}

/// One workspace group of the switcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct WorkspaceGroupView {
    /// Exact `cwd`, or [`WorkspaceGroupView::OTHER_GROUP_ID`] for sessions whose
    /// Source reported no working directory.
    pub id: String,
    pub name: String,
    pub path: Option<String>,
    pub session_ids: Vec<String>,
}

impl WorkspaceGroupView {
    pub const OTHER_GROUP_ID: &'static str = "workspace.other";
}

/// Session switcher snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionListSnapshot {
    pub revision: u64,
    pub host_id: String,
    pub status: LoadStatus,
    pub error: Option<AppError>,
    pub rows: Vec<SessionRow>,
    pub groups: Vec<WorkspaceGroupView>,
    pub showing_cached: bool,
    pub complete: bool,
    pub query: String,
    pub shows_archived: bool,
    pub archived_count: u32,
}

// ---------------------------------------------------------------------------
// Conversation
// ---------------------------------------------------------------------------

/// Author role of one timeline item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ItemRole {
    User,
    Assistant,
    Tool,
    Notice,
    System,
}

/// Settlement state of one timeline item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ItemState {
    /// Confirmed by the source.
    Committed,
    /// Locally submitted, not yet confirmed.
    Pending,
    /// Core proved the submission failed.
    Failed,
    /// The attempt ended without committing.
    Interrupted,
}

/// Evidence state of one tool activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ToolRunState {
    Unknown,
    Preparing,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Abandoned,
}

/// Typed payload of one timeline block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum BlockPayload {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Tool {
        call_id: String,
        name: String,
        summary: Option<String>,
        state: ToolRunState,
        progress: Option<String>,
        failure_code: Option<String>,
    },
    Notice {
        category: String,
        state: String,
        summary: Option<String>,
    },
    Attachment {
        media_type: String,
        name: String,
        size: u64,
        available: bool,
        reference: String,
    },
}

/// One ordered block of a timeline item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct TimelineBlock {
    pub block_id: String,
    /// True while the block is still receiving preview deltas.
    pub streaming: bool,
    pub payload: BlockPayload,
}

/// One merged history/live/optimistic timeline item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct TimelineItem {
    /// Committed message id, or the local optimistic id while pending.
    pub item_id: String,
    pub role: ItemRole,
    pub state: ItemState,
    pub blocks: Vec<TimelineBlock>,
    pub authored_at_unix_ms: i64,
    pub attempt_id: Option<String>,
    /// Stable client identity of an optimistic submission.
    pub client_id: Option<String>,
}

/// Streaming block kind of the reply preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum PreviewKind {
    Text,
    Reasoning,
}

/// One streaming preview block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PreviewBlock {
    pub block_id: String,
    pub kind: PreviewKind,
    pub text: String,
    /// The preview lost a frame and the final message must repair it.
    pub incomplete: bool,
}

/// One live tool activity shown before its committed block arrives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ToolView {
    pub call_id: String,
    pub name: String,
    pub summary: Option<String>,
    pub state: ToolRunState,
    pub progress: Option<String>,
    pub failure_code: Option<String>,
}

/// Reply currently streaming from the source.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct LivePreview {
    pub attempt_id: Option<String>,
    pub blocks: Vec<PreviewBlock>,
    pub tools: Vec<ToolView>,
    pub incomplete: bool,
}

impl LivePreview {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.tools.is_empty()
    }
}

/// One queue row. Attachments are described, never fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct QueueItemView {
    pub item_id: String,
    pub placement: String,
    pub delivery_id: Option<String>,
    pub text: String,
    pub attachments: Vec<AttachmentSummary>,
    pub actions: Vec<QueueItemAction>,
}

/// One queued attachment description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AttachmentSummary {
    pub media_type: String,
    pub name: String,
    pub size: u64,
    pub available: bool,
}

/// Queue mutation the source advertises for one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum QueueItemAction {
    Edit,
    Remove,
    Promote,
}

/// Source queue observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct QueueView {
    pub available: bool,
    pub running: bool,
    pub items: Vec<QueueItemView>,
}

/// One approval as rendered by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ApprovalItem {
    pub approval_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub state: String,
    pub decision: String,
    pub instance_id: String,
    pub review_action: String,
    pub review_target: String,
    pub review_impact: String,
    /// `complete`, `incomplete` or `unavailable`.
    pub review_availability: String,
}

impl ApprovalItem {
    /// Only a pending approval with reviewed facts may be acted on.
    pub fn is_actionable(&self) -> bool {
        self.state.eq_ignore_ascii_case("APPROVAL_STATE_PENDING")
    }
}

/// Readiness of the question facet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppQuestionFreshness {
    Loading,
    Current,
    Stale,
    Unavailable,
    Unsupported,
}

/// One selectable question option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionOptionView {
    pub label: String,
    pub description: Option<String>,
}

/// One question inside a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionItemView {
    pub id: String,
    pub question: String,
    pub detail: Option<String>,
    pub header: Option<String>,
    pub options: Vec<AppQuestionOptionView>,
    pub multi_select: bool,
}

/// One answerable question batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionBatchView {
    pub batch_id: String,
    pub phase: String,
    pub answerable: bool,
    pub content_unavailable: bool,
    pub questions: Vec<AppQuestionItemView>,
}

/// Whole question facet for the open conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionsView {
    pub freshness: AppQuestionFreshness,
    pub error: Option<AppError>,
    pub batches: Vec<AppQuestionBatchView>,
}

impl Default for AppQuestionsView {
    fn default() -> Self {
        Self {
            freshness: AppQuestionFreshness::Loading,
            error: None,
            batches: Vec::new(),
        }
    }
}

/// One answer supplied by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct QuestionAnswerInput {
    pub id: String,
    pub selected: Vec<String>,
    pub custom: Option<String>,
}

/// Lifecycle of the most recent send/stop command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppCommandStatus {
    Idle,
    Submitted,
    Accepted,
    Settled,
    Uncertain,
    Rejected,
}

/// Command lifecycle rendered by the composer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppCommandView {
    pub status: AppCommandStatus,
    pub command_id: Option<String>,
    pub request_id: Option<String>,
    pub message_id: Option<String>,
    pub delivery: Option<AppDeliveryChoice>,
    pub error: Option<AppError>,
    /// The send settled but reading its exact reply content failed.
    pub reply_error: Option<AppError>,
}

impl Default for AppCommandView {
    fn default() -> Self {
        Self {
            status: AppCommandStatus::Idle,
            command_id: None,
            request_id: None,
            message_id: None,
            delivery: None,
            error: None,
            reply_error: None,
        }
    }
}

/// Older-history traversal state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct HistoryView {
    pub loading: bool,
    /// The visible window came from the Host-scoped transcript cache.
    pub cached: bool,
    pub has_more: bool,
    pub complete: bool,
    pub error: Option<AppError>,
}

impl Default for HistoryView {
    fn default() -> Self {
        Self {
            loading: false,
            cached: false,
            has_more: true,
            complete: false,
            error: None,
        }
    }
}

/// Live observation state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct WatchView {
    pub live: bool,
    pub ended: bool,
    pub reconnecting: bool,
}

/// State of the native quiescence wait for the open conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum WaitPhase {
    #[default]
    Idle,
    Waiting,
    Quiescent,
    ApprovalInput,
    QuestionInput,
    TimedOut,
    Cancelled,
    Failed,
}

/// One wait observation; `wait_id` is set only while a wait is active.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct WaitView {
    pub phase: WaitPhase,
    pub wait_id: Option<String>,
}

/// Everything the composer needs to decide which controls to show.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ComposerCapabilities {
    pub can_send: bool,
    pub can_interrupt: bool,
    pub can_approve: bool,
    pub can_answer_questions: bool,
    pub can_read_queue: bool,
    pub can_edit_queue: bool,
    pub can_remove_queue: bool,
    pub can_promote_queue: bool,
    pub can_fork: bool,
    pub can_select_model: bool,
    pub attachments: bool,
    pub live_text: bool,
    pub live_reasoning: bool,
    pub tool_activity: bool,
}

/// Delivery choices plus the selected one.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DeliverySelection {
    pub choices: Vec<AppDeliveryChoice>,
    pub default_choice: Option<AppDeliveryChoice>,
    pub selected: Option<AppDeliveryChoice>,
}

/// Conversation snapshot rendered by the timeline screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ConversationSnapshot {
    pub revision: u64,
    pub session: Option<SessionRef>,
    pub status: LoadStatus,
    pub error: Option<AppError>,
    pub timeline: Vec<TimelineItem>,
    pub preview: LivePreview,
    /// Persisted composer draft for the open session.
    pub draft: Option<String>,
    pub composer: ComposerCapabilities,
    pub delivery: DeliverySelection,
    pub queue: Option<QueueView>,
    pub queue_status: LoadStatus,
    pub queue_error: Option<AppError>,
    pub approvals: Vec<ApprovalItem>,
    pub questions: AppQuestionsView,
    pub command: AppCommandView,
    pub history: HistoryView,
    pub watch: WatchView,
    pub wait: WaitView,
}

// ---------------------------------------------------------------------------
// Session management
// ---------------------------------------------------------------------------

/// One model choice value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppModelChoiceView {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}

/// One reasoning effort offered by a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppModelEffortView {
    pub id: String,
    pub name: String,
}

/// One selectable model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppModelEntryView {
    pub id: String,
    pub name: String,
    pub efforts: Vec<AppModelEffortView>,
    pub default_effort: String,
}

/// One provider group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppModelProviderView {
    pub id: String,
    pub name: String,
    pub models: Vec<AppModelEntryView>,
}

/// One provider that failed to load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppModelProviderFailureView {
    pub id: String,
    pub name: String,
    pub code: String,
}

/// Authoritative model catalog plus its stable fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppModelCatalogView {
    pub default_selection: Option<AppModelChoiceView>,
    pub providers: Vec<AppModelProviderView>,
    pub failures: Vec<AppModelProviderFailureView>,
    pub complete: bool,
    pub effect_scope: String,
    /// Stable identity used to detect a stale picker before selecting.
    pub fingerprint: String,
}

/// One row the model picker renders, already flattened and annotated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ModelPickerChoice {
    pub provider: String,
    pub provider_name: String,
    pub model: String,
    pub model_name: String,
    pub effort: Option<String>,
    pub effort_name: Option<String>,
    /// Matches the catalog's source default.
    pub is_default: bool,
    /// Matches the choice the next turn will use.
    pub is_effective: bool,
}

/// Resolved badge describing the model the next turn will use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct EffectiveModelView {
    pub provider: String,
    pub model: String,
    pub model_name: String,
    pub effort: Option<String>,
    pub effort_name: Option<String>,
    /// The source fell back to its default instead of an explicit choice.
    pub is_fallback: bool,
    /// A selection is pending in the source.
    pub pending: bool,
}

/// Whole model picker projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ModelPickerView {
    pub choices: Vec<ModelPickerChoice>,
    pub effective: Option<EffectiveModelView>,
    /// The loaded catalog no longer contains the attempted choice.
    pub stale: bool,
    /// Model name shown when the source is on its default effort.
    pub default_note: Option<String>,
}

/// Mutation lifecycle shared by create/fork/select.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum MutationStatus {
    Idle,
    Submitting,
    Confirmed,
    Uncertain,
    Failed,
}

/// One capability flag set reported for a session or Agent.
///
/// This is a projection of Core's capability record so a shell can render the
/// management actions without importing Core or re-deriving policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppSessionCapabilities {
    pub history: bool,
    pub resumable_history: bool,
    pub live_text: bool,
    pub interrupt: bool,
    pub approvals: bool,
    pub live_reasoning: bool,
    pub tool_activity: bool,
    pub conversation_notices: bool,
    pub attachments: bool,
    pub history_page: bool,
    pub history_exact: bool,
    pub send_followup: bool,
    pub delivery_modes: Vec<String>,
    pub model_selection: bool,
    pub pending_queue_read: bool,
    pub pending_queue_edit: bool,
    pub pending_queue_remove: bool,
    pub pending_queue_steer: bool,
    pub questions_read: bool,
    pub questions_answer_open: bool,
    pub questions_answer_continued: bool,
    pub session_fork: bool,
}

impl From<crate::api::SessionCapabilities> for AppSessionCapabilities {
    fn from(value: crate::api::SessionCapabilities) -> Self {
        Self {
            history: value.history,
            resumable_history: value.resumable_history,
            live_text: value.live_text,
            interrupt: value.interrupt,
            approvals: value.approvals,
            live_reasoning: value.live_reasoning,
            tool_activity: value.tool_activity,
            conversation_notices: value.conversation_notices,
            attachments: value.attachments,
            history_page: value.history_page,
            history_exact: value.history_exact,
            send_followup: value.send_followup,
            delivery_modes: value.delivery_modes,
            model_selection: value.model_selection,
            pending_queue_read: value.pending_queue_read,
            pending_queue_edit: value.pending_queue_edit,
            pending_queue_remove: value.pending_queue_remove,
            pending_queue_steer: value.pending_queue_steer,
            questions_read: value.questions_read,
            questions_answer_open: value.questions_answer_open,
            questions_answer_continued: value.questions_answer_continued,
            session_fork: value.session_fork,
        }
    }
}

/// One Host-qualified session summary for the management screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppSessionDetail {
    pub host_id: String,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
    pub running: bool,
    pub agent_available: bool,
    pub blank: bool,
    pub parent_session_id: String,
    pub origin: String,
    /// Origin source instance. Empty when the Host predates routing.
    pub instance_id: String,
    pub history_cursor: String,
    pub queued_prompts: u32,
    /// The capabilities the Source reported. `None` means it reported none;
    /// callers must not synthesize support.
    pub capabilities: Option<AppSessionCapabilities>,
    /// Fork is offered only when the Source advertised it.
    pub can_fork: bool,
}

impl AppSessionDetail {
    pub fn from_summary(host_id: &str, summary: crate::api::SessionSummary) -> Self {
        let can_fork = summary
            .source_capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.session_fork);
        Self {
            host_id: host_id.to_owned(),
            session_id: summary.session_id,
            title: summary.title,
            cwd: summary.cwd,
            created_at_unix_ms: summary.created_at_unix_ms,
            updated_at_unix_ms: summary.updated_at_unix_ms,
            running: summary.running,
            agent_available: summary.agent_available,
            blank: summary.blank,
            parent_session_id: summary.parent_session_id,
            origin: summary.origin,
            instance_id: summary.instance_id,
            history_cursor: summary.history_cursor,
            queued_prompts: summary.queued_prompts,
            capabilities: summary.source_capabilities.map(Into::into),
            can_fork,
        }
    }
}

/// One visible Agent row for session creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppSessionAgent {
    pub agent_id: String,
    pub product: String,
    pub name: String,
    pub profile: String,
    pub status: String,
    pub availability: String,
    pub conflict: bool,
    pub checked: bool,
    pub sessions: u64,
    pub clients: u64,
    pub last_seen_unix_ms: i64,
    pub current_instance_id: Option<String>,
    pub store_scope: String,
    pub capabilities: AppSessionCapabilities,
}

impl From<crate::api::SourceInstance> for AppSessionAgent {
    fn from(value: crate::api::SourceInstance) -> Self {
        Self {
            agent_id: value.agent_id,
            product: value.product,
            name: value.name,
            profile: value.profile,
            status: value.status,
            availability: match value.availability {
                crate::api::SourceAvailability::Unspecified => "unspecified",
                crate::api::SourceAvailability::Online => "online",
                crate::api::SourceAvailability::Offline => "offline",
                crate::api::SourceAvailability::Stale => "stale",
            }
            .to_owned(),
            conflict: value.conflict,
            checked: value.checked,
            sessions: value.sessions,
            clients: value.clients,
            last_seen_unix_ms: value.last_seen_unix_ms,
            current_instance_id: value.current_instance_id,
            store_scope: value.store_scope,
            capabilities: value.capabilities.into(),
        }
    }
}

/// Passive session model observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppSessionModelView {
    pub pending: Option<AppModelChoiceView>,
    pub last_used: Option<AppModelChoiceView>,
    pub default_selection: Option<AppModelChoiceView>,
    pub default_is_fallback: bool,
    pub next: Option<AppModelChoiceView>,
    pub pending_known: bool,
}

impl From<crate::api::SessionModel> for AppSessionModelView {
    fn from(value: crate::api::SessionModel) -> Self {
        Self {
            pending: value.pending.as_ref().map(Into::into),
            last_used: value.last_used.as_ref().map(Into::into),
            default_selection: value.default_selection.as_ref().map(Into::into),
            default_is_fallback: value.default_is_fallback,
            next: value.next.as_ref().map(Into::into),
            pending_known: value.pending_known,
        }
    }
}

/// Create-session projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CreateSessionView {
    pub status: MutationStatus,
    pub session_id: Option<String>,
    pub error: Option<AppError>,
    /// The failure may be retried with the same values.
    pub retryable: bool,
    /// The command receipt, when Core journaled one.
    pub command: Option<AppCommandView>,
    /// Host-reported lifecycle disposition (`READY`, `FAILED`, `UNKNOWN`, ...).
    pub disposition: Option<String>,
    pub warning_code: Option<String>,
    pub operation_id: Option<String>,
    pub phase: Option<String>,
    pub reason_code: Option<String>,
    pub reconcile_mode: Option<String>,
    pub reconcile_key: Option<String>,
}

impl Default for CreateSessionView {
    fn default() -> Self {
        Self {
            status: MutationStatus::Idle,
            session_id: None,
            error: None,
            retryable: false,
            command: None,
            disposition: None,
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            reconcile_mode: None,
            reconcile_key: None,
        }
    }
}

/// Fork projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ForkSessionView {
    pub status: MutationStatus,
    pub child_session_id: Option<String>,
    pub working_directory: Option<String>,
    pub working_directory_error: Option<AppError>,
    pub error: Option<AppError>,
    pub parent_session_id: Option<String>,
    /// The command receipt, when Core journaled one.
    pub command: Option<AppCommandView>,
    pub disposition: Option<String>,
    pub warning_code: Option<String>,
    pub operation_id: Option<String>,
    pub phase: Option<String>,
    pub reason_code: Option<String>,
    pub retryable: bool,
    pub reconcile_mode: Option<String>,
    pub reconcile_key: Option<String>,
    /// Authoritative child detail read after the fork. A failed read keeps the
    /// confirmed child identity.
    pub child: Option<AppSessionDetail>,
    pub child_error: Option<AppError>,
}

impl Default for ForkSessionView {
    fn default() -> Self {
        Self {
            status: MutationStatus::Idle,
            child_session_id: None,
            working_directory: None,
            working_directory_error: None,
            error: None,
            parent_session_id: None,
            command: None,
            disposition: None,
            warning_code: None,
            operation_id: None,
            phase: None,
            reason_code: None,
            retryable: false,
            reconcile_mode: None,
            reconcile_key: None,
            child: None,
            child_error: None,
        }
    }
}

/// Model-selection projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ModelSelectionView {
    pub status: MutationStatus,
    pub selected: Option<AppModelChoiceView>,
    /// Host-reported default persistence token.
    pub default_persistence: Option<String>,
    pub error: Option<AppError>,
    /// Scope the selection affected, when the Source reported one.
    pub effect_scope: Option<String>,
    /// The command receipt, when Core journaled one.
    pub command: Option<AppCommandView>,
    /// The Source explicitly confirmed that its default was persisted.
    pub default_persistence_confirmed: bool,
    /// Core journaled a command; a no-op selection has no recovery identity.
    pub submitted: bool,
}

impl Default for ModelSelectionView {
    fn default() -> Self {
        Self {
            status: MutationStatus::Idle,
            selected: None,
            default_persistence: None,
            error: None,
            effect_scope: None,
            command: None,
            default_persistence_confirmed: false,
            submitted: false,
        }
    }
}

/// Request values for a Host-scoped create.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionCreateRequest {
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
    pub agent_preset: Option<String>,
    pub preferred_session_id: Option<String>,
    pub instance_id: Option<String>,
}

/// Session-management snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionManagementSnapshot {
    pub revision: u64,
    pub host_id: String,
    pub session: Option<SessionRef>,
    pub catalog: Option<AppModelCatalogView>,
    pub catalog_status: LoadStatus,
    pub catalog_error: Option<AppError>,
    pub picker: Option<ModelPickerView>,
    /// Passive session model observation for the scoped session.
    pub session_model: Option<AppSessionModelView>,
    pub session_model_status: LoadStatus,
    pub session_model_error: Option<AppError>,
    pub selection: ModelSelectionView,
    pub create: CreateSessionView,
    pub fork: ForkSessionView,
    /// Last loaded summary for the scoped session.
    pub details: Option<AppSessionDetail>,
    pub details_status: LoadStatus,
    pub details_error: Option<AppError>,
    /// Agents visible for the Host last probed for creation.
    pub agents: Vec<AppSessionAgent>,
    pub agents_host_id: String,
    pub agents_status: LoadStatus,
    pub agents_error: Option<AppError>,
    /// Whether the probed Host advertises native creation.
    pub create_supported: bool,
    /// False until a capability probe completed, even if it failed.
    pub create_supported_known: bool,
    pub create_supported_error: Option<AppError>,
    /// Create is offered only when the Host supports it and an Agent is known.
    pub can_create: bool,
}

// ---------------------------------------------------------------------------
// Attachments
// ---------------------------------------------------------------------------

/// Transfer direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum TransferDirection {
    Upload,
    Download,
}

/// Transfer lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum TransferState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Native export outcome reported by the platform share sheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppExportOutcome {
    Exported,
    Cancelled,
    Failed,
}

/// One verified local attachment commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AttachmentResult {
    pub path: String,
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
    pub media_type: String,
    pub verified: bool,
}

/// One attachment transfer rendered by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AttachmentTransfer {
    pub attachment_ref: String,
    pub session: Option<SessionRef>,
    pub direction: TransferDirection,
    pub name: String,
    pub media_type: String,
    pub state: TransferState,
    pub received: u64,
    pub total: u64,
    pub local_path: Option<String>,
    pub verified: bool,
    /// Verified commit metadata once the transfer completed.
    pub result: Option<AttachmentResult>,
    pub error: Option<AppError>,
    pub export: Option<AppExportOutcome>,
}

/// Display metadata for one committed attachment occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppAttachmentDescriptor {
    pub session: SessionRef,
    pub attachment_ref: String,
    pub name: String,
    pub media_type: String,
    pub size: u64,
    pub available: bool,
}

/// Attachment store snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AttachmentsSnapshot {
    pub revision: u64,
    pub transfers: Vec<AttachmentTransfer>,
    /// Metadata for references described by the shell or the open
    /// conversation. Bytes are never fetched here.
    pub descriptors: Vec<AppAttachmentDescriptor>,
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// One Host row inside a diagnostics capture.
///
/// `host_ref` is local-only decoration metadata and is never part of the
/// exported document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppDiagnosticsHost {
    pub label: String,
    pub host_ref: String,
    pub connection_state: String,
}

/// One redacted diagnostic summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DiagnosticsSnapshot {
    pub revision: u64,
    pub loading: bool,
    pub error: Option<AppError>,
    pub capture_id: Option<String>,
    pub captured_at_unix_ms: Option<i64>,
    pub summary: Option<String>,
    /// Stable code of the most recent retained local failure.
    pub last_failure_code: Option<String>,
    pub host_labels: Vec<String>,
    /// Anonymous labels plus local-only Host references from the capture.
    pub hosts: Vec<AppDiagnosticsHost>,
    pub redacted_fields: Vec<String>,
    /// Exact UTF-8 document preview/save consumers render.
    pub document_text: String,
    /// Authoritative report bytes.
    pub document: Vec<u8>,
    pub document_bytes: u64,
    pub export_path: Option<String>,
    pub exported_bytes: Option<u64>,
}

#[cfg(test)]
mod tests {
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
                can_fork: false,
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
                status: LoadStatus::Idle,
                error: None,
                rows: Vec::new(),
                groups: Vec::new(),
                showing_cached: false,
                complete: false,
                query: String::new(),
                shows_archived: false,
                archived_count: 0,
            },
            conversation: ConversationSnapshot {
                revision: 0,
                session: None,
                status: LoadStatus::Idle,
                error: None,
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
        };
        assert!(approval.is_actionable());
        approval.state = "APPROVAL_STATE_APPROVED".into();
        assert!(!approval.is_actionable());
    }

    #[test]
    fn workspace_other_id_is_the_documented_sentinel() {
        assert_eq!(WorkspaceGroupView::OTHER_GROUP_ID, "workspace.other");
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
}
