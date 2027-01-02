//! Hub facade, routed operation admission and watch publication.
//!
//! This module is the only place where grants, the registry, inventory, the
//! journal and adapters meet. Adapters never see grants, journal rows, session
//! aliases or public identifiers: they receive one exact [`NativeCommand`] or
//! one native approval/question reference after the Host has admitted the
//! operation.
//!
//! Admission order is fixed:
//!
//! 1. protocol version, before any disclosure or dispatch;
//! 2. device grant and operation right (unclassified operations are denied);
//! 3. checked instance and visibility generation;
//! 4. instance capability (a missing capability is a typed rejection);
//! 5. session alias, incarnation and scope proof;
//! 6. durable journal admission;
//! 7. exact incarnation fence immediately before the native call.
//!
//! A duplicate operation id with the same payload digest returns the recorded
//! receipt and never invokes the adapter again. A changed digest is a conflict.
//! Transport loss after dispatch is `Unknown`; a crash between admission and
//! receipt recovers as `Unknown`.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::sync::mpsc;

use crate::adapter::{AdapterError, AgentAdapter, AgentCandidate, AttachedInstance};

use crate::authority::{AuthorityBinding, AuthorityManager};
use crate::error::{HubError, HubResult};
use crate::grants::{Grant, Grants, PublicKeyRef};
use crate::inventory::Inventory;
use crate::isolation::{Isolation, IsolationConfig};
use crate::lock::StateLock;
use crate::registry::{RegisteredInstance, Registry};
use crate::store::{
    Admission, ApprovalAdmission, AttachmentRow, Availability, InstanceRow, JournalRow,
    JournalState, NewJournal, SessionRow, Store,
};
use crate::types::{
    approval_digest_v2, digest_hex, ApprovalRequest, Decision, DeviceId, HistoryCursor,
    HistoryMessage, NativeCommand, NativeSessionId, NativeTurnId, OperationKind, PublicApprovalId,
    PublicQuestionId, PublicSessionId, QuestionAnswer, QuestionRequest, QueueEntry, RejectCode,
    RemotePathRef, Rights, ScopeProof, ServiceMode, SessionPage, SessionSummary, StagedFile,
    StoreKind, TurnInput, VisibilityGeneration, CURRENT_PROTOCOL_VERSION,
};
use crate::util::{now_unix_ms, random_hex};

mod question;
mod wait;
pub(crate) use question::{question_guard, RoutedQuestionInventory};
mod watch;

/// Hub configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct HubConfig {
    pub state_dir: PathBuf,
    pub protocol_version: u32,
}

impl fmt::Debug for HubConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubConfig")
            .field("protocol_version", &self.protocol_version)
            .finish_non_exhaustive()
    }
}

impl HubConfig {
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_dir: state_dir.into(),
            protocol_version: CURRENT_PROTOCOL_VERSION,
        }
    }
}

/// Where an operation is targeted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationTarget {
    /// Stable, authority-scoped logical Agent ID.
    Instance(String),
    /// Opaque public session id.
    Session(PublicSessionId),
    /// Resolve the exact target from an approval or question alias.
    Auto,
}

/// Typed operation input. The payload must agree with [`RoutedOperation::kind`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationPayload {
    None,
    Create {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preferred_session: Option<PublicSessionId>,
        cwd: Option<String>,
        workspace: Option<String>,
        preset: Option<String>,
    },
    ReadHistory {
        cursor: Option<HistoryCursor>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cut: Option<HistoryCursor>,
        limit: usize,
        #[serde(default)]
        max_bytes: usize,
        exact: Option<String>,
    },
    MessageReply {
        submitted: String,
    },
    SendText {
        text: String,
        images: Vec<crate::InputImage>,
    },
    Deliver {
        text: String,
        images: Vec<crate::InputImage>,
        /// Decrypted or inline local files the Host staged for this prompt.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<StagedFile>,
        /// Canonical Host paths the prompt references without transferring
        /// bytes.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        remote_refs: Vec<RemotePathRef>,
        mode: crate::DeliveryMode,
    },
    Steer {
        turn: String,
        text: String,
    },
    Interrupt {
        turn: Option<String>,
    },
    Fork {
        from_turn: Option<String>,
    },
    SetModel {
        model: String,
        effort: Option<String>,
        /// Optional logical-Agent selector from the wire request. It is kept in
        /// the digest and fenced against the session's owning Agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instance_id: Option<String>,
    },
    Approval {
        public_id: PublicApprovalId,
        decision: Decision,
        digest_hex: String,
        version: i64,
    },
    Question {
        public_id: PublicQuestionId,
        answer: QuestionAnswer,
    },
    BatchQuestion(crate::question::BatchAnswer),
    CancelBatchQuestion(crate::question::BatchCancel),
    QueueEdit {
        item: String,
        text: String,
    },
    QueueRemove {
        item: String,
    },
    QueuePromote {
        item: String,
    },
    AttachmentOpen {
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
    ListModels,
    QueueList,
    /// Composer `/` command and skill catalog for one Agent instance.
    ListComposerCommands {
        /// Optional public session id scoping the catalog; absent means the
        /// instance-wide catalog.
        session: Option<PublicSessionId>,
    },
}

/// One client-minted routed operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutedOperation {
    pub operation_id: String,
    pub protocol_version: u32,
    pub target: OperationTarget,
    pub kind: OperationKind,
    pub payload: OperationPayload,
    pub deadline_ms: u64,
}

/// Terminal or in-flight state of a routed operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiptState {
    Admitted,
    Confirmed,
    Rejected,
    Unknown,
    Denied,
    FailedBeforeDispatch,
}

/// Durable receipt returned to the calling device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OperationReceipt {
    pub operation_id: String,
    pub state: ReceiptState,
    pub instance: Option<String>,
    pub session: Option<PublicSessionId>,
    pub detail: Option<String>,
    pub result: Option<serde_json::Value>,
}

/// Outcome of the pre-resolution journal lookup for a retryable operation.
///
/// The transport checks the journal before resolving attachments so a retry
/// whose relay object expired can short-circuit. A stored row whose digest is
/// not the current request digest may still be the legacy N-1 row journaled
/// under `operation_digest` of the resolved operation; the caller proves that
/// against the legacy digest before reporting a conflict.
pub enum JournalLookup {
    /// No control journal row exists for the operation id yet.
    Absent,
    /// The stored row matches the supplied request digest exactly. `receipt` is
    /// the committed receipt to replay without resolving or dispatching.
    Exact(OperationReceipt),
    /// A row exists with a different digest. `receipt` is its journaled
    /// receipt and `digest` the stored digest; the caller may recover it only
    /// if it proves the legacy resolved-operation digest matches. Otherwise the
    /// payload is different and the operation conflicts.
    DigestMismatch {
        receipt: OperationReceipt,
        digest: String,
    },
}

/// Public approval facts and digest, never the native guard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutedApproval {
    pub approval_id: PublicApprovalId,
    pub session: PublicSessionId,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub digest_hex: String,
    /// Public instance that owns the native approval.
    pub instance: String,
    /// Recorded decision token (`approve`/`reject`) while the outcome settles.
    pub decision: Option<String>,
    /// Terminal alias outcome (`resolved`, `confirmed`, `unknown`, ...). A
    /// native resolution records an outcome without a device decision, so the
    /// wire projection reports it as terminal instead of pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

/// Public question facts, never the native guard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutedQuestion {
    pub question_id: PublicQuestionId,
    pub session: PublicSessionId,
    pub prompt: String,
    pub options: Vec<crate::types::QuestionOption>,
    pub allows_free_text: bool,
    pub answers: Option<usize>,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub instance: String,
    pub answered: bool,
    pub digest_hex: String,
}

/// Committed source events mapped to public identifiers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutedEvent {
    SessionUpserted {
        instance: String,
        session: PublicSessionId,
        title: String,
        stale: bool,
    },
    SessionWithdrawn {
        instance: String,
        session: PublicSessionId,
    },
    HistoryBatch {
        session: PublicSessionId,
        from: Option<HistoryCursor>,
        messages: Vec<HistoryMessage>,
        cursor: HistoryCursor,
    },
    HistoryReset {
        session: PublicSessionId,
        reason: String,
    },
    ApprovalRequested {
        instance: String,
        approval: RoutedApproval,
    },
    ApprovalResolved {
        approval: PublicApprovalId,
    },
    QuestionRequested {
        instance: String,
        question: RoutedQuestion,
    },
    QuestionResolved {
        question: PublicQuestionId,
    },
    QuestionsChanged {
        session: PublicSessionId,
    },
    RunPhaseChanged {
        session: PublicSessionId,
        running: bool,
    },
    QueueChanged {
        session: PublicSessionId,
        entries: Vec<QueueEntry>,
    },
    Live {
        session: PublicSessionId,
        attempt: String,
        update: crate::LiveUpdate,
    },
    /// Committed events were missed for one instance only; resynchronize from
    /// that source's authoritative history.
    Gap {
        instance: String,
        reason: String,
    },
}

/// Stream of routed events for one watch.
pub struct WatchHandle {
    pub baseline: Option<HistoryCursor>,
    pub events: mpsc::Receiver<RoutedEvent>,
}

impl fmt::Debug for WatchHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WatchHandle").finish_non_exhaustive()
    }
}

/// A source offered by discovery.
#[derive(Clone)]
pub struct DiscoveredSource {
    pub product_key: String,
    pub can_start: bool,
    pub candidate: AgentCandidate,
}

impl fmt::Debug for DiscoveredSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveredSource")
            .field("product_key", &self.product_key)
            .field("label", &self.candidate.label)
            .field("install", &self.candidate.install)
            .field("live", &self.candidate.live)
            .finish_non_exhaustive()
    }
}

/// One catalog row. Labels and capabilities are source data and therefore
/// require read rights.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogInstance {
    #[serde(rename = "agent_id")]
    pub public_id: String,
    #[serde(rename = "product")]
    pub product_key: String,
    #[serde(rename = "name")]
    pub label: String,
    #[serde(rename = "status")]
    pub availability: Availability,
    pub profile: String,
    pub conflict: bool,
    pub sessions: u64,
    pub clients: u64,
    pub last_seen_unix_ms: i64,
    pub current_instance_id: Option<String>,
    pub store: StoreKind,
    pub capabilities: Vec<String>,
    pub visibility_generation: u64,
    pub connected: bool,
    /// Owner sharing state. A device catalog only contains `true` rows; the
    /// local owner projection reports both.
    pub checked: bool,
}

/// Current incarnation details for the local owner only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerAgentIncarnation {
    pub current_instance_id: String,
    pub endpoint: String,
    pub started_at_unix_ms: i64,
}

/// Creation selection across eligible instances.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogSelection {
    /// No eligible target; the client must report an actionable unavailable
    /// result instead of guessing.
    Unavailable,
    /// Exactly one eligible target can be used directly.
    Single(String),
    /// Multiple eligible targets require an explicit selection.
    Multiple,
}

/// Checked-instance catalog shared by every authorized device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    /// Authority-scoped generation that advances whenever the checked set or
    /// a checked Agent's incarnation or catalog-visible availability changes.
    pub visibility_generation: u64,
    pub instances: Vec<CatalogInstance>,
    pub selection: CatalogSelection,
}

/// Display-safe service projection for the local owner's tray.
///
/// This is an in-process value. It never travels over a device connection and
/// contains no secret, path or endpoint material.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub mode: Option<ServiceMode>,
    pub authority: Option<String>,
    pub enrolled: bool,
    pub protocol_version: u32,
}

/// One visible session in a scoped list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisibleSession {
    pub session_id: PublicSessionId,
    pub title: String,
    pub cwd: Option<String>,
    pub parent_session_id: Option<String>,
    pub updated_at_unix_ms: i64,
    pub stale: bool,
    pub verified_target: bool,
    pub running: bool,
    pub queued_prompts: u32,
    pub needs_confirmation: bool,
    pub archived: bool,
}

/// Scoped session list for one instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionList {
    pub instance: String,
    pub availability: Availability,
    pub visibility_generation: u64,
    pub sessions: Vec<VisibleSession>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentOpen {
    pub handle: String,
    pub media_type: String,
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentChunk {
    pub data: Vec<u8>,
    pub offset: u64,
    pub total_size: u64,
    pub final_chunk: bool,
    pub sha256: Option<Vec<u8>>,
}

/// Inventory refresh result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InventoryRefresh {
    pub instance: String,
    pub replaced_membership: bool,
    pub complete: bool,
    pub pages: usize,
    pub reason: String,
}

/// The Hub service.
pub struct Hub {
    config: HubConfig,
    store: Arc<Store>,
    authority: Arc<AuthorityManager>,
    grants: Arc<Grants>,
    registry: Arc<Registry>,
    inventory: Arc<Inventory>,
    isolation: Isolation,
    adapters: RwLock<BTreeMap<String, Arc<dyn AgentAdapter>>>,
    state_lock: Mutex<StateLock>,
    /// Broadcasts every authority switch so watches installed for the previous
    /// authority stop forwarding instead of delivering old-authority events
    /// into a connection that now belongs to the replacement authority.
    authority_changes: tokio::sync::broadcast::Sender<()>,
    closed: AtomicBool,
    agent_changes: tokio::sync::broadcast::Sender<String>,
    catalog_changes: tokio::sync::broadcast::Sender<()>,
    open_answers: question::OpenAnswers,
    grant_revocations: tokio::sync::watch::Sender<()>,
    /// Last time a background inventory refresh was scheduled per checked
    /// instance. `ListSessions` is never blocked on an adapter crawl, so a
    /// burst of list requests coalesces into one debounced refresh.
    inventory_refresh: Mutex<std::collections::BTreeMap<String, std::time::Instant>>,
    /// Whether the one-time crash-leftover sweep for transport staging/spool
    /// has already run for this Hub instance. A transport rebuild reuses the
    /// same Hub (and state lock) and must not delete live staged attachments.
    transport_startup_cleanup_done: AtomicBool,
    /// Test-only observation of how many times `owner_catalog` projected the
    /// Agent rows. Lets polling surfaces prove they share one projection per
    /// read instead of recomputing it in each consumer.
    #[cfg(feature = "test-support")]
    owner_catalog_reads: std::sync::atomic::AtomicUsize,
}

impl Hub {
    /// Claims the one-time crash-leftover sweep for this Hub instance.
    ///
    /// Returns `true` only on the first call for this `Hub` (startup on a state
    /// directory that may hold leftovers from a crashed process). Subsequent
    /// `HostRouter` rebuilds on the same live `Hub` return `false` so active
    /// session staging survives relay reconfiguration.
    pub(crate) fn claim_transport_startup_cleanup(&self) -> bool {
        !self
            .transport_startup_cleanup_done
            .swap(true, Ordering::SeqCst)
    }
}

impl fmt::Debug for Hub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub")
            .field("authority", &self.authority.current())
            .field("closed", &self.closed.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

mod actions;
mod alerts;
mod dispatch;

pub(crate) use alerts::AlertTarget;

pub(crate) struct ResolvedTarget {
    instance: InstanceRow,
    session: Option<SessionRow>,
    attachment: Option<AttachmentRow>,
}

/// Native call outcome normalized for journaling.
#[derive(Clone, Debug)]
pub(crate) enum NativeCallOutcome {
    Confirmed(serde_json::Value),
    Rejected(RejectCode, String),
    Unknown(String),
    Value(ReceiptState, serde_json::Value),
}

impl NativeCallOutcome {
    /// Detail strings a transport caller turns into a richer lifecycle receipt
    /// instead of a plain error code.
    const LIFECYCLE_DETAILS: [&'static str; 3] = [
        "create_workspace_not_found",
        "create_preset_not_found",
        "source_no_complete_turn",
    ];

    /// Rejection detail text must stay aligned with the journaled code: the
    /// immediate reply maps the detail back to a wire `ErrorCode`, while
    /// durable recovery maps the stored code. Keeping only the lifecycle
    /// exceptions as literal text makes both paths select the same code.
    fn rejected(code: RejectCode, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        if Self::LIFECYCLE_DETAILS.contains(&detail.as_str()) {
            Self::Rejected(code, detail)
        } else {
            Self::Rejected(code, code.wire_code().into())
        }
    }

    fn from(outcome: crate::types::ExecutionOutcome) -> Self {
        match outcome {
            crate::types::ExecutionOutcome::Confirmed(receipt) => Self::Confirmed(
                serde_json::to_value(receipt).unwrap_or_else(|_| serde_json::json!({})),
            ),
            crate::types::ExecutionOutcome::Rejected { code, .. } => Self::rejected(code, ""),
            crate::types::ExecutionOutcome::Unknown { .. } => {
                Self::Unknown("native outcome is uncertain".into())
            }
        }
    }

    fn from_error(error: AdapterError) -> Self {
        match error {
            AdapterError::Unsupported => Self::rejected(RejectCode::Unsupported, ""),
            AdapterError::Rejected(code) => Self::rejected(code, ""),
            AdapterError::CreateWorkspaceNotFound => {
                Self::rejected(RejectCode::NotFound, "create_workspace_not_found")
            }
            AdapterError::CreatePresetNotFound => {
                Self::rejected(RejectCode::NotFound, "create_preset_not_found")
            }
            AdapterError::AttachmentRejected(_) => Self::rejected(RejectCode::ScopeDenied, ""),
            AdapterError::Unauthorized => Self::rejected(RejectCode::ScopeDenied, ""),
            AdapterError::Transport(_)
            | AdapterError::Protocol(_)
            | AdapterError::ResponseTooLarge
            | AdapterError::Internal(_) => Self::Unknown("native outcome is uncertain".into()),
        }
    }

    /// A read has no native side effect, so a response that cannot carry one
    /// complete message is a definite `payload_too_large` rather than an
    /// uncertain outcome the client should retry. This keeps the wire class the
    /// history path already reports when the Host's own page budget is exceeded.
    fn from_read_error(error: AdapterError) -> Self {
        match error {
            AdapterError::ResponseTooLarge
            | AdapterError::Rejected(RejectCode::PayloadTooLarge) => {
                Self::rejected(RejectCode::PayloadTooLarge, "")
            }
            other => Self::from_error(other),
        }
    }

    fn from_hub_error(error: &HubError) -> Self {
        match error {
            HubError::InvalidRequest(_) => Self::rejected(RejectCode::InvalidRequest, ""),
            HubError::ScopeDenied => Self::rejected(RejectCode::ScopeDenied, ""),
            _ => Self::Unknown("native outcome is uncertain".into()),
        }
    }

    fn state(&self) -> JournalState {
        match self {
            Self::Confirmed(_) | Self::Value(ReceiptState::Confirmed, _) => JournalState::Confirmed,
            Self::Value(ReceiptState::Rejected, _) | Self::Rejected(..) => JournalState::Rejected,
            Self::Value(ReceiptState::Unknown, _) | Self::Unknown(_) => JournalState::Unknown,
            Self::Value(ReceiptState::Denied, _) => JournalState::Denied,
            _ => JournalState::Unknown,
        }
    }

    fn code(&self) -> Option<RejectCode> {
        match self {
            Self::Rejected(code, _) => Some(*code),
            Self::Value(ReceiptState::Rejected, _) => Some(RejectCode::Internal),
            _ => None,
        }
    }

    fn detail(&self) -> String {
        match self {
            Self::Confirmed(_) => "source confirmed acceptance".into(),
            Self::Rejected(_, detail) => detail.clone(),
            Self::Unknown(detail) => detail.clone(),
            Self::Value(state, _) => format!("read {state:?}"),
        }
    }

    fn result(&self) -> Option<serde_json::Value> {
        match self {
            Self::Confirmed(value) => Some(value.clone()),
            Self::Value(_, value) => Some(value.clone()),
            _ => None,
        }
    }
}

fn native_command(operation: &RoutedOperation, session: &SessionRow) -> HubResult<NativeCommand> {
    let session_id = NativeSessionId(session.native_id.clone());
    Ok(match &operation.payload {
        OperationPayload::SendText { text, images } => NativeCommand::Send {
            request_id: operation.operation_id.clone(),
            session: session_id,
            input: if images.is_empty() {
                TurnInput::Text(text.clone())
            } else {
                TurnInput::WithImages {
                    text: text.clone(),
                    images: images.clone(),
                }
            },
        },
        OperationPayload::Deliver {
            text,
            images,
            files,
            remote_refs,
            mode,
        } => NativeCommand::Send {
            request_id: operation.operation_id.clone(),
            session: session_id,
            // Attachments need the richer prompt shape; a plain text or
            // image-only delivery keeps the older input for adapters that
            // predate staged files and Host path references.
            input: if files.is_empty() && remote_refs.is_empty() {
                TurnInput::Deliver {
                    text: text.clone(),
                    images: images.clone(),
                    mode: *mode,
                }
            } else {
                TurnInput::Content {
                    text: text.clone(),
                    images: images.clone(),
                    files: files.clone(),
                    remote_refs: remote_refs.clone(),
                    mode: *mode,
                }
            },
        },
        OperationPayload::Steer { turn, text } => NativeCommand::Send {
            request_id: operation.operation_id.clone(),
            session: session_id,
            input: TurnInput::Steer {
                turn: NativeTurnId(turn.clone()),
                text: text.clone(),
            },
        },
        OperationPayload::Interrupt { turn } => NativeCommand::Interrupt {
            session: session_id,
            turn: turn.clone().map(NativeTurnId),
        },
        OperationPayload::Fork { from_turn } => NativeCommand::Fork {
            session: session_id,
            from_turn: from_turn.clone().map(NativeTurnId),
        },
        OperationPayload::SetModel { model, effort, .. } => NativeCommand::SetModel {
            session: session_id,
            model: model.clone(),
            effort: effort.clone(),
        },
        OperationPayload::QueueEdit { item, text } => NativeCommand::QueueEdit {
            session: session_id,
            item: item.clone(),
            text: text.clone(),
        },
        OperationPayload::QueueRemove { item } => NativeCommand::QueueRemove {
            session: session_id,
            item: item.clone(),
        },
        OperationPayload::QueuePromote { item } => NativeCommand::QueuePromote {
            session: session_id,
            item: item.clone(),
        },
        OperationPayload::AttachmentOpen { attachment } => NativeCommand::AttachmentOpen {
            session: session_id,
            attachment: attachment.clone(),
        },
        OperationPayload::AttachmentPull {
            handle,
            offset,
            len,
        } => NativeCommand::AttachmentPull {
            handle: handle.clone(),
            offset: *offset,
            len: *len,
        },
        OperationPayload::AttachmentClose { handle } => NativeCommand::AttachmentClose {
            handle: handle.clone(),
        },
        _ => {
            return Err(HubError::InvalidRequest(
                "operation has no native command".into(),
            ))
        }
    })
}

fn payload_matches(kind: &OperationKind, payload: &OperationPayload) -> bool {
    matches!(
        (kind, payload),
        (
            OperationKind::ReadHistory,
            OperationPayload::ReadHistory { .. }
        ) | (
            OperationKind::ReadMessageReply,
            OperationPayload::MessageReply { .. }
        ) | (
            OperationKind::CreateSession,
            OperationPayload::Create { .. }
        ) | (
            OperationKind::Send,
            OperationPayload::SendText { .. } | OperationPayload::Deliver { .. }
        ) | (OperationKind::Send, OperationPayload::Steer { .. })
            | (OperationKind::Interrupt, OperationPayload::Interrupt { .. })
            | (OperationKind::Fork, OperationPayload::Fork { .. })
            | (OperationKind::SetModel, OperationPayload::SetModel { .. })
            | (OperationKind::Approve, OperationPayload::Approval { .. })
            | (
                OperationKind::AnswerQuestion,
                OperationPayload::Question { .. }
                    | OperationPayload::BatchQuestion(_)
                    | OperationPayload::CancelBatchQuestion(_)
            )
            | (OperationKind::QueueEdit, OperationPayload::QueueEdit { .. })
            | (
                OperationKind::QueueRemove,
                OperationPayload::QueueRemove { .. }
            )
            | (
                OperationKind::QueuePromote,
                OperationPayload::QueuePromote { .. }
            )
            | (
                OperationKind::AttachmentOpen,
                OperationPayload::AttachmentOpen { .. }
            )
            | (
                OperationKind::AttachmentPull,
                OperationPayload::AttachmentPull { .. }
            )
            | (
                OperationKind::AttachmentClose,
                OperationPayload::AttachmentClose { .. }
            )
            | (OperationKind::ListModels, OperationPayload::ListModels)
            | (OperationKind::QueueList, OperationPayload::QueueList)
            | (
                OperationKind::ListComposerCommands,
                OperationPayload::ListComposerCommands { .. }
            )
            | (OperationKind::ReadState, OperationPayload::None)
            | (OperationKind::ReadModel, OperationPayload::None)
            | (OperationKind::ListInstances, OperationPayload::None)
            | (OperationKind::ListSessions, OperationPayload::None)
            | (OperationKind::Watch, OperationPayload::None)
            | (OperationKind::Unknown(_), _)
    )
}

fn is_mutating(kind: &OperationKind) -> bool {
    matches!(
        kind,
        OperationKind::Send
            | OperationKind::Interrupt
            | OperationKind::Fork
            | OperationKind::SetModel
            | OperationKind::QueueEdit
            | OperationKind::QueueRemove
            | OperationKind::QueuePromote
            | OperationKind::Approve
            | OperationKind::AnswerQuestion
    )
}

/// Canonical digest N-1 Hubs journaled for one resolved operation (and still
/// used for operations without a pre-resolution request digest).
pub(crate) fn operation_digest(operation: &RoutedOperation) -> HubResult<String> {
    digest_with_payload(operation, &operation.payload)
}

fn digest_with_payload(
    operation: &RoutedOperation,
    payload: &OperationPayload,
) -> HubResult<String> {
    #[derive(Serialize)]
    struct Canonical<'a> {
        protocol_version: u32,
        target: &'a OperationTarget,
        kind: &'a OperationKind,
        payload: &'a OperationPayload,
    }
    let canonical = Canonical {
        protocol_version: operation.protocol_version,
        target: &operation.target,
        kind: &operation.kind,
        payload,
    };
    let encoded = serde_json::to_vec(&canonical)
        .map_err(|error| HubError::InvalidRequest(error.to_string()))?;
    let mut hasher = Sha256::new();
    hasher.update(b"whalerein/hub-operation/v1");
    hasher.update([0u8]);
    hasher.update(encoded);
    Ok(hex::encode(hasher.finalize()))
}

fn duplicate_receipt(
    operation: &RoutedOperation,
    row: &JournalRow,
    digest: &str,
) -> HubResult<OperationReceipt> {
    if row.digest != digest {
        // Legacy journal digests. A changed digest conflicts unless the stored
        // row holds one of the digests this exact resolved operation could have
        // been journaled under by an earlier Hub; a different payload still
        // produces neither and conflicts.
        //
        // 1. N-1 journaled `operation_digest` over the resolved operation,
        //    which for a file-bearing send is the `Deliver` payload with
        //    resolved staged files/remote refs. The transport now pins the
        //    pre-resolution `SendMessage` digest for new attachment rows, so a
        //    retry of a legacy row reaches here with the new digest and must
        //    still recover the committed receipt.
        let resolved_legacy = operation_digest(operation)?;
        if row.digest == resolved_legacy {
            return Ok(receipt_from_journal(row));
        }
        // 2. Earlier wire sends were journaled without a delivery mode; an
        //    exact `SendText` match may recover that old receipt.
        // 3. The model selector was previously ignored and absent from the
        //    digest; a matching old selector-less row remains recoverable.
        let legacy_payload = match &operation.payload {
            OperationPayload::Deliver { text, images, .. } => Some(OperationPayload::SendText {
                text: text.clone(),
                images: images.clone(),
            }),
            OperationPayload::SetModel { model, effort, .. } => Some(OperationPayload::SetModel {
                model: model.clone(),
                effort: effort.clone(),
                instance_id: None,
            }),
            _ => None,
        };
        if let Some(payload) = legacy_payload {
            if row.digest == digest_with_payload(operation, &payload)? {
                return Ok(receipt_from_journal(row));
            }
        }
        return Err(HubError::OperationConflict(operation.operation_id.clone()));
    }
    Ok(receipt_from_journal(row))
}

/// Rejection details that select a richer wire code or lifecycle receipt
/// instead of only naming the rejection class. Both durable recovery and an
/// immediate duplicate reply must preserve them.
fn is_rich_rejection_detail(detail: &str) -> bool {
    NativeCallOutcome::LIFECYCLE_DETAILS.contains(&detail)
        || matches!(
            detail,
            "capability_missing" | "selection_required" | "instance_unavailable"
        )
}

/// Canonical detail for a target fenced immediately before dispatch.
///
/// Durable recovery maps the persisted `stale_target` code to `Conflict`. A
/// safe diagnostic suffix may follow `": "`; the canonical prefix alone
/// selects the wire class so immediate and durable replies agree.
pub(crate) const TARGET_CHANGED_BEFORE_DISPATCH: &str = "target_changed_before_dispatch";

fn is_canonical_fence_detail(detail: &str) -> bool {
    detail == TARGET_CHANGED_BEFORE_DISPATCH
        || detail
            .strip_prefix(TARGET_CHANGED_BEFORE_DISPATCH)
            .is_some_and(|suffix| suffix.starts_with(": "))
}

/// One journaled rejection has one wire class: recovery selects it from the
/// durable `code`, so an immediate duplicate must not fall back to legacy
/// free-text `detail` when that detail no longer names a richer outcome.
/// A pre-dispatch fence failure recovers its wire class from the durable `code`
/// too, preserving canonical details (with their safe diagnostic suffix).
fn durable_rejection_detail(row: &JournalRow) -> Option<String> {
    let keep_detail = match row.state {
        JournalState::Rejected => row.detail.as_deref().is_some_and(is_rich_rejection_detail),
        JournalState::FailedBeforeDispatch => {
            row.detail.as_deref().is_some_and(is_canonical_fence_detail)
        }
        _ => return row.detail.clone(),
    };
    if keep_detail {
        return row.detail.clone();
    }
    row.code.clone().or_else(|| row.detail.clone())
}

fn receipt_from_journal(row: &JournalRow) -> OperationReceipt {
    OperationReceipt {
        operation_id: row.operation_id.clone(),
        state: receipt_state(row.state),
        instance: row.instance_public.clone(),
        session: row
            .public_session
            .as_deref()
            .and_then(|value| PublicSessionId::from_hex(value).ok()),
        detail: durable_rejection_detail(row),
        result: row
            .result
            .as_deref()
            .and_then(|value| serde_json::from_str(value).ok()),
    }
}

fn receipt_state(state: JournalState) -> ReceiptState {
    match state {
        JournalState::Admitted => ReceiptState::Admitted,
        JournalState::Confirmed => ReceiptState::Confirmed,
        JournalState::Rejected => ReceiptState::Rejected,
        JournalState::Unknown => ReceiptState::Unknown,
        JournalState::Denied => ReceiptState::Denied,
        JournalState::FailedBeforeDispatch => ReceiptState::FailedBeforeDispatch,
    }
}

fn state_label(state: JournalState) -> &'static str {
    match state {
        JournalState::Admitted => "admitted",
        JournalState::Confirmed => "confirmed",
        JournalState::Rejected => "rejected",
        JournalState::Unknown => "unknown",
        JournalState::Denied => "denied",
        JournalState::FailedBeforeDispatch => "failed_before_dispatch",
    }
}

fn denial_for(error: &HubError) -> (JournalState, Option<RejectCode>, &'static str) {
    match error {
        HubError::NotChecked => (
            JournalState::Denied,
            Some(RejectCode::ScopeDenied),
            "instance_not_checked",
        ),
        HubError::AgentConflict => (
            JournalState::Denied,
            Some(RejectCode::Conflict),
            "agent_conflict",
        ),
        HubError::Offline => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "instance_offline",
        ),
        HubError::StaleTarget => (
            JournalState::Denied,
            Some(RejectCode::StaleTarget),
            "stale_target",
        ),
        HubError::ScopeDenied => (
            JournalState::Denied,
            Some(RejectCode::ScopeDenied),
            "scope_denied",
        ),
        HubError::Unsupported => (
            JournalState::Rejected,
            Some(RejectCode::Unsupported),
            "capability_missing",
        ),
        HubError::SelectionRequired => (
            JournalState::Rejected,
            Some(RejectCode::InvalidRequest),
            "selection_required",
        ),
        HubError::InstanceUnavailable => (
            JournalState::Rejected,
            Some(RejectCode::NotFound),
            "instance_unavailable",
        ),
        HubError::InstanceNotFound => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "instance_not_found",
        ),
        HubError::SessionNotFound => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "session_not_found",
        ),
        HubError::Expired => (JournalState::Denied, Some(RejectCode::Expired), "expired"),
        HubError::AlreadyDecided => (
            JournalState::Denied,
            Some(RejectCode::Conflict),
            "already_decided",
        ),
        HubError::ApprovalNotFound | HubError::QuestionNotFound => (
            JournalState::Denied,
            Some(RejectCode::NotFound),
            "not_found",
        ),
        HubError::ApprovalGuardMismatch => (
            JournalState::Denied,
            Some(RejectCode::InvalidRequest),
            "approval_guard_mismatch",
        ),
        HubError::InvalidRequest(_) => (
            JournalState::Denied,
            Some(RejectCode::InvalidRequest),
            "invalid_request",
        ),
        _ => (JournalState::Denied, None, "denied"),
    }
}

fn normalize_answer(
    options: &[crate::types::QuestionOption],
    answer: &QuestionAnswer,
) -> QuestionAnswer {
    let selected = answer
        .selected
        .iter()
        .map(|selected| {
            options
                .iter()
                .find(|option| option.id == *selected || option.label == *selected)
                .map(|option| option.id.clone())
                .unwrap_or_else(|| selected.clone())
        })
        .collect();
    QuestionAnswer {
        selected,
        free_text: answer.free_text.clone(),
    }
}

fn valid_answer(
    options: &[crate::types::QuestionOption],
    allows_free_text: bool,
    answers: Option<usize>,
    answer: &QuestionAnswer,
) -> bool {
    if let Some(free_text) = &answer.free_text {
        if !allows_free_text && !free_text.is_empty() {
            return false;
        }
    }
    if answer.selected.len() > options.len() {
        return false;
    }
    for selected in &answer.selected {
        if !options.iter().any(|option| &option.id == selected) {
            return false;
        }
    }
    if let Some(expected) = answers {
        if answer.selected.len() != expected {
            return false;
        }
    }
    !(answer.selected.is_empty()
        && answer
            .free_text
            .as_deref()
            .map(str::is_empty)
            .unwrap_or(true))
}

fn error_kind(error: &AdapterError) -> &'static str {
    match error {
        AdapterError::CreateWorkspaceNotFound | AdapterError::CreatePresetNotFound => "not_found",
        AdapterError::Rejected(_) => "rejected",
        AdapterError::Transport(_) => "transport",
        AdapterError::Protocol(_) => "protocol",
        AdapterError::Unsupported => "unsupported",
        AdapterError::Unauthorized => "unauthorized",
        AdapterError::ResponseTooLarge => "payload_too_large",
        AdapterError::AttachmentRejected(_) => "attachment",
        AdapterError::Internal(_) => "internal",
    }
}

/// Map one adapter watch-start failure to the Hub error that preserves its
/// definite class. A source that rejects a watch start because the Session is
/// gone, the target moved, or the capability/credentials/response are unusable
/// must reach the client with that wire class instead of collapsing into
/// `internal`/uncertain; only unclassified or infrastructure failures stay
/// `HubError::Adapter` (mapped to a retryable internal error).
pub(crate) fn watch_start_error(error: AdapterError) -> HubError {
    match error {
        AdapterError::Rejected(RejectCode::NotFound) => HubError::SessionNotFound,
        AdapterError::Rejected(RejectCode::StaleTarget) => HubError::StaleTarget,
        AdapterError::Rejected(RejectCode::Conflict) | AdapterError::Rejected(RejectCode::Busy) => {
            HubError::Busy
        }
        AdapterError::Rejected(RejectCode::Expired) => HubError::Expired,
        AdapterError::Rejected(RejectCode::Unsupported) | AdapterError::Unsupported => {
            HubError::Unsupported
        }
        AdapterError::Unauthorized => HubError::SourceUnauthorized,
        AdapterError::Rejected(RejectCode::ScopeDenied) => HubError::ScopeDenied,
        AdapterError::Rejected(RejectCode::PayloadTooLarge) | AdapterError::ResponseTooLarge => {
            HubError::SourceResponseTooLarge
        }
        AdapterError::Rejected(RejectCode::InvalidRequest) => {
            HubError::InvalidRequest("invalid_request".into())
        }
        // The adapter's RPC rejection does not carry the peer's protocol
        // numbers; the stable class is what the client acts on.
        AdapterError::Rejected(RejectCode::ProtocolMismatch) => HubError::ProtocolMismatch {
            offered: 0,
            expected: 0,
        },
        AdapterError::Transport(_) => HubError::Offline,
        other => HubError::Adapter(format!("watch could not start ({})", error_kind(&other))),
    }
}

fn question_digest(public_id: &str, version: i64) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(format!("whalerein/v2/question|{public_id}|{version}").as_bytes());
    hex::encode(hasher.finalize())
}

fn routed_question(row: crate::store::QuestionRow, instance: String) -> HubResult<RoutedQuestion> {
    Ok(RoutedQuestion {
        question_id: PublicQuestionId::from_hex(&row.public_id)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored question ID".into()))?,
        session: PublicSessionId::from_hex(&row.public_session)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored session ID".into()))?,
        prompt: row.prompt,
        options: row.options,
        allows_free_text: row.allows_free_text,
        answers: row.answers,
        version: row.version,
        expires_at_unix_ms: row.expires_at_unix_ms,
        digest_hex: question_digest(&row.public_id, row.version),
        instance,
        answered: row.answered,
    })
}

fn approval_row_digest(row: &crate::store::ApprovalRow) -> String {
    digest_hex(&approval_digest_v2(
        &row.public_id,
        &row.public_session,
        &row.tool_name,
        &row.call_id,
        &row.reason,
        "",
        "",
        "",
        "unavailable",
        row.version,
        row.expires_at_unix_ms,
    ))
}

fn routed_approval(row: crate::store::ApprovalRow, instance: String) -> HubResult<RoutedApproval> {
    let digest_hex = approval_row_digest(&row);
    Ok(RoutedApproval {
        approval_id: PublicApprovalId::from_hex(&row.public_id)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored approval ID".into()))?,
        session: PublicSessionId::from_hex(&row.public_session)
            .map_err(|_| crate::StoreError::Corrupt("invalid stored session ID".into()))?,
        tool_name: row.tool_name,
        call_id: row.call_id,
        reason: row.reason,
        version: row.version,
        expires_at_unix_ms: row.expires_at_unix_ms,
        digest_hex,
        instance,
        decision: row.decision,
        outcome: row.outcome,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    use crate::adapter::{EndpointRef, InstallState};
    use crate::synthetic::{session, SyntheticAdapter, SyntheticInstanceSpec};

    #[test]
    fn delivery_mode_is_part_of_new_receipts_and_legacy_sends_remain_recoverable() {
        use crate::DeliveryMode;
        let mut operation = RoutedOperation {
            operation_id: "delivery".into(),
            protocol_version: 1,
            target: OperationTarget::Session(PublicSessionId::from_hex("01".repeat(16)).unwrap()),
            kind: OperationKind::Send,
            payload: OperationPayload::SendText {
                text: "fixture".into(),
                images: Vec::new(),
            },
            deadline_ms: 1000,
        };
        let legacy_digest = operation_digest(&operation).unwrap();
        let mut recorded = JournalRow {
            grant_id: "grant".into(),
            operation_id: operation.operation_id.clone(),
            digest: legacy_digest,
            kind: "send".into(),
            instance_public: None,
            public_session: None,
            incarnation: None,
            state: JournalState::Confirmed,
            code: None,
            detail: None,
            result: None,
        };
        operation.payload = OperationPayload::Deliver {
            text: "fixture".into(),
            images: Vec::new(),
            files: Vec::new(),
            remote_refs: Vec::new(),
            mode: DeliveryMode::EnqueueAfterRun,
        };
        let enqueue = operation_digest(&operation).unwrap();
        assert_eq!(
            duplicate_receipt(&operation, &recorded, &enqueue)
                .unwrap()
                .state,
            ReceiptState::Confirmed,
        );
        recorded.digest = enqueue;
        operation.payload = OperationPayload::Deliver {
            text: "fixture".into(),
            images: Vec::new(),
            files: Vec::new(),
            remote_refs: Vec::new(),
            mode: DeliveryMode::Steer,
        };
        let steer = operation_digest(&operation).unwrap();
        assert!(matches!(
            duplicate_receipt(&operation, &recorded, &steer),
            Err(HubError::OperationConflict(_))
        ));
    }

    #[test]
    fn model_selector_is_digest_bound_and_legacy_rows_stay_recoverable() {
        let mut operation = RoutedOperation {
            operation_id: "model".into(),
            protocol_version: 1,
            target: OperationTarget::Session(PublicSessionId::from_hex("01".repeat(16)).unwrap()),
            kind: OperationKind::SetModel,
            payload: OperationPayload::SetModel {
                model: "p/m".into(),
                effort: Some("high".into()),
                instance_id: None,
            },
            deadline_ms: 1000,
        };
        let legacy_digest = operation_digest(&operation).unwrap();
        let recorded = JournalRow {
            grant_id: "grant".into(),
            operation_id: operation.operation_id.clone(),
            digest: legacy_digest,
            kind: "set_model".into(),
            instance_public: None,
            public_session: None,
            incarnation: None,
            state: JournalState::Confirmed,
            code: None,
            detail: None,
            result: None,
        };
        // The old Host ignored the selector and omitted it from the digest. A
        // retry that now carries the matching selector must still recover the
        // old receipt instead of reporting an operation conflict.
        operation.payload = OperationPayload::SetModel {
            model: "p/m".into(),
            effort: Some("high".into()),
            instance_id: Some("agent-a".into()),
        };
        let selected = operation_digest(&operation).unwrap();
        assert_eq!(
            duplicate_receipt(&operation, &recorded, &selected)
                .unwrap()
                .state,
            ReceiptState::Confirmed,
        );
        // A different model still cannot reuse the operation id.
        operation.payload = OperationPayload::SetModel {
            model: "p/other".into(),
            effort: Some("high".into()),
            instance_id: Some("agent-a".into()),
        };
        let changed = operation_digest(&operation).unwrap();
        assert!(matches!(
            duplicate_receipt(&operation, &recorded, &changed),
            Err(HubError::OperationConflict(_))
        ));
    }

    struct StaticCandidateAdapter {
        product: &'static str,
        show_unavailable: bool,
        candidates: Vec<AgentCandidate>,
    }

    #[async_trait]
    impl AgentAdapter for StaticCandidateAdapter {
        fn product_key(&self) -> &'static str {
            self.product
        }

        fn keep_unavailable_candidates(&self) -> bool {
            self.show_unavailable
        }

        async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
            Ok(self.candidates.clone())
        }

        async fn attach(
            &self,
            _candidate: &AgentCandidate,
        ) -> Result<AttachedInstance, AdapterError> {
            Err(AdapterError::Unsupported)
        }
    }

    fn unavailable_candidate(
        fingerprint: &str,
        label: &str,
        install: InstallState,
        live: bool,
    ) -> AgentCandidate {
        AgentCandidate {
            product: "fake".into(),
            agent_key: format!("registration-{fingerprint}"),
            profile: label.into(),
            locator: None,
            display_hint: label.into(),
            instance_id: None,
            registration_key: format!("registration-{fingerprint}"),
            label: label.into(),
            endpoint: EndpointRef {
                fingerprint: fingerprint.into(),
                descriptor: String::new(),
            },
            store: StoreKind::Isolated,
            install,
            live,
        }
    }

    #[tokio::test]
    async fn owner_catalog_is_local_only_and_device_catalog_requires_a_grant() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
        hub.set_authority(
            crate::types::AuthorityId::parse("cloud:acct:ws").expect("authority"),
            ServiceMode::Cloud,
        )
        .expect("authority");
        let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "reg-a",
            "Instance A",
            "fp-a",
            StoreKind::Isolated,
        )
        .with_session(session("native-1", "One", true, true, None))]));
        hub.register_adapter(adapter.clone()).expect("adapter");
        let source = hub.discover().await.expect("discover").remove(0);
        hub.attach(&source).await.expect("attach");

        // Local owner sees the instance even before a device grant exists.
        let owner = hub.owner_catalog().expect("owner catalog");
        assert_eq!(owner.len(), 1);
        assert!(!owner[0].checked);
        assert!(hub.attach_state(&owner[0].public_id).is_some());
        let status = hub.service_status();
        assert_eq!(status.mode, Some(ServiceMode::Cloud));
        assert_eq!(status.protocol_version, CURRENT_PROTOCOL_VERSION);
        assert!(status.enrolled);

        let instance = &owner[0].public_id;
        assert!(matches!(
            hub.owner_session_for_native(instance, "native-1"),
            Err(HubError::SessionNotFound)
        ));
        hub.set_checked(instance, true).unwrap();
        hub.refresh_inventory(instance).await.unwrap();
        let visible = hub.owner_sessions(instance).unwrap();
        let alias = hub.owner_session_for_native(instance, "native-1").unwrap();
        assert_eq!(alias, visible.sessions[0].session_id);
        assert!(matches!(
            hub.owner_session_for_native(instance, "missing"),
            Err(HubError::SessionNotFound)
        ));

        // A device path without a grant discloses nothing.
        let device = DeviceId::parse("phone").expect("device");
        assert!(matches!(hub.catalog(&device), Err(HubError::Unauthorized)));
    }

    #[tokio::test]
    async fn unstable_agent_discovery_stays_local_and_cannot_be_shared() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::parse("cloud:acct:ws").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        let mut unstable = unavailable_candidate(
            "ambiguous-profile",
            "Unverified Codex",
            InstallState::Installed,
            true,
        );
        unstable.product = "codex".into();
        unstable.agent_key.clear();
        hub.register_adapter(Arc::new(StaticCandidateAdapter {
            product: "codex",
            show_unavailable: true,
            candidates: vec![unstable],
        }))
        .unwrap();

        let source = hub.discover().await.unwrap().remove(0);
        assert_eq!(source.candidate.label, "Unverified Codex");
        assert!(source.candidate.agent_key.is_empty());
        assert!(matches!(
            hub.attach(&source).await,
            Err(HubError::IdentityUnstable)
        ));
        assert!(hub.agent_for_source(&source).is_none());

        let device = DeviceId::parse("fixture-device").unwrap();
        hub.admit_cloud_device(
            &device,
            PublicKeyRef::from_public_key(&[5; 32]),
            crate::Rights::FULL,
        )
        .unwrap();
        assert!(hub.catalog(&device).unwrap().instances.is_empty());
        assert_eq!(hub.shared_agent_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn owner_agent_incarnation_is_redacted_and_stays_in_its_authority() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        let authority = crate::AuthorityId::parse("cloud:acct:ws").unwrap();
        hub.set_authority(authority.clone(), ServiceMode::Cloud)
            .unwrap();
        let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "private-profile-key",
            "Fixture",
            "endpoint-fingerprint",
            StoreKind::Isolated,
        )]));
        let mut candidate = adapter.candidate("private-profile-key").unwrap();
        candidate.endpoint.descriptor = "unix:/private/socket-fixture".into();
        hub.register_adapter(adapter).unwrap();
        let agent = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        let source = DiscoveredSource {
            product_key: "synthetic".into(),
            can_start: false,
            candidate,
        };
        assert!(hub.has_source_incarnation(&agent.public_id, &source));
        let mut changed = source.clone();
        changed.candidate.endpoint.fingerprint = "changed-endpoint".into();
        assert!(!hub.has_source_incarnation(&agent.public_id, &changed));
        changed = source.clone();
        changed.candidate.instance_id = Some("replacement-incarnation".into());
        assert!(!hub.has_source_incarnation(&agent.public_id, &changed));
        let details = hub
            .owner_agent_incarnation(&agent.public_id)
            .unwrap()
            .unwrap();
        assert_eq!(details.endpoint, "Unix socket");
        assert_eq!(details.current_instance_id, agent.incarnation);
        assert!(details.started_at_unix_ms > 0);
        let json = serde_json::to_string(&details).unwrap();
        assert!(!json.contains("socket-fixture"));
        assert!(!json.contains("private-profile-key"));

        hub.set_checked(&agent.public_id, true).unwrap();
        assert!(matches!(
            hub.forget_agent(&agent.public_id),
            Err(HubError::InvalidRequest(_))
        ));
        hub.set_authority(
            crate::AuthorityId::parse("cloud:acct:another").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        assert!(matches!(
            hub.owner_agent_incarnation(&agent.public_id),
            Err(HubError::InstanceNotFound)
        ));
        assert!(!hub.has_source_incarnation(&agent.public_id, &source));
        hub.set_authority(authority, ServiceMode::Cloud).unwrap();
        assert_eq!(hub.owner_agent_incarnation(&agent.public_id).unwrap(), None);
        assert!(hub.owner_catalog().unwrap()[0].checked);
    }

    #[tokio::test]
    async fn owner_catalog_and_incarnation_use_adapter_presentation() {
        struct BrandedAdapter(SyntheticAdapter);

        #[async_trait]
        impl AgentAdapter for BrandedAdapter {
            fn product_key(&self) -> &'static str {
                self.0.product_key()
            }

            fn display_name(&self) -> &'static str {
                "Studio Agent"
            }

            fn endpoint_label(&self) -> Option<&'static str> {
                Some("Local Studio bridge")
            }

            async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
                self.0.discover().await
            }

            async fn attach(
                &self,
                candidate: &AgentCandidate,
            ) -> Result<AttachedInstance, AdapterError> {
                self.0.attach(candidate).await
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::standalone("fixture").unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        let adapter = BrandedAdapter(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "fixture-registration",
            "Desk",
            "fixture-endpoint",
            StoreKind::Isolated,
        )]));
        hub.register_adapter(Arc::new(adapter)).unwrap();
        let discovered = hub.discover().await.unwrap();
        let attached = hub.attach(&discovered[0]).await.unwrap();
        let catalog = hub.owner_catalog().unwrap();
        assert_eq!(catalog[0].public_id, attached.public_id);
        assert_eq!(catalog[0].label, "Studio Agent · Desk");
        let incarnation = hub
            .owner_agent_incarnation(&attached.public_id)
            .unwrap()
            .unwrap();
        assert_eq!(incarnation.endpoint, "Local Studio bridge");
    }

    /// Attach failures that carry a definite, display-safe class keep it;
    /// transport and local-endpoint diagnostics stay a generic internal
    /// failure for the desktop caller.
    #[tokio::test]
    async fn attach_preserves_actionable_adapter_classes() {
        type AttachFailureCase = (fn() -> AdapterError, fn(&HubError) -> bool, &'static str);
        let cases: [AttachFailureCase; 3] = [
            (
                || AdapterError::Unsupported,
                |error| matches!(error, HubError::Unsupported),
                "unsupported",
            ),
            (
                || AdapterError::Rejected(RejectCode::ProtocolMismatch),
                |error| {
                    matches!(
                        error,
                        HubError::ProtocolMismatch {
                            offered: 0,
                            expected: 0
                        }
                    )
                },
                "protocol mismatch",
            ),
            (
                || AdapterError::Transport("socket closed".into()),
                |error| {
                    matches!(
                        error,
                        HubError::Adapter(detail) if detail.contains("(transport)")
                    )
                },
                "transport",
            ),
        ];
        for (error, expected, name) in cases {
            let dir = tempfile::tempdir().expect("temp dir");
            let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
            hub.set_authority(
                crate::AuthorityId::standalone("fixture").expect("authority"),
                ServiceMode::Standalone,
            )
            .expect("authority");
            let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
                "attach-error-reg",
                "Fixture",
                "attach-error-fingerprint",
                StoreKind::Isolated,
            )
            .with_attach_error(error)]));
            hub.register_adapter(adapter).expect("adapter");
            let discovered = hub.discover().await.expect("discover");
            let source = discovered.into_iter().next().expect("candidate");
            let failure = hub.attach(&source).await.expect_err(name);
            assert!(expected(&failure), "{name}: {failure:?}");
        }
    }

    /// The attachment-read mapper keeps non-authorization deterministic classes
    /// (protocol, input, state, payload, capability) intact and pins the classes
    /// that intentionally stay under the non-retryable scope outcome: native
    /// authorization/scope denials and the pending missing/expired decision.
    #[test]
    fn attachment_read_error_preserves_non_auth_classes_and_pins_scope_denials() {
        use crate::transport::router::hub_error;
        use whalerein_proto::ErrorCode;

        let cases: Vec<(AdapterError, ErrorCode, &'static str)> = vec![
            (
                AdapterError::Rejected(RejectCode::ProtocolMismatch),
                ErrorCode::ProtocolVersionIncompatible,
                "protocol version incompatible",
            ),
            (
                AdapterError::Rejected(RejectCode::InvalidRequest),
                ErrorCode::InvalidArgument,
                "invalid_request",
            ),
            (
                AdapterError::Rejected(RejectCode::StaleTarget),
                ErrorCode::Conflict,
                "stale target",
            ),
            (
                AdapterError::Rejected(RejectCode::Conflict),
                ErrorCode::Conflict,
                "busy",
            ),
            (
                AdapterError::Rejected(RejectCode::Busy),
                ErrorCode::Conflict,
                "busy",
            ),
            (
                AdapterError::Rejected(RejectCode::Unsupported),
                ErrorCode::UnsupportedCapability,
                "unsupported",
            ),
            (
                AdapterError::Unsupported,
                ErrorCode::UnsupportedCapability,
                "unsupported",
            ),
            (
                AdapterError::Rejected(RejectCode::PayloadTooLarge),
                ErrorCode::PayloadTooLarge,
                "source response exceeds the transport budget",
            ),
            (
                AdapterError::Rejected(RejectCode::Internal),
                ErrorCode::Internal,
                "adapter failure: attachment read failed (rejected)",
            ),
            (
                AdapterError::Transport("socket closed".into()),
                ErrorCode::Internal,
                "adapter failure: attachment read failed (transport)",
            ),
            // Pinned scope outcome: authorization/scope denials and the pending
            // missing/expired product/WIRE decision (§10.5A).
            (
                AdapterError::AttachmentRejected("native read failed".into()),
                ErrorCode::Forbidden,
                "scope_denied",
            ),
            (
                AdapterError::Unauthorized,
                ErrorCode::Forbidden,
                "scope_denied",
            ),
            (
                AdapterError::Rejected(RejectCode::ScopeDenied),
                ErrorCode::Forbidden,
                "scope_denied",
            ),
            (
                AdapterError::Rejected(RejectCode::NotFound),
                ErrorCode::Forbidden,
                "scope_denied",
            ),
            (
                AdapterError::Rejected(RejectCode::Expired),
                ErrorCode::Forbidden,
                "scope_denied",
            ),
        ];
        for (error, expected_code, expected_detail) in cases {
            let actual = hub_error(super::actions::attachment_read_error(error));
            assert_eq!(actual, (expected_code, expected_detail.to_string()));
        }
    }

    #[tokio::test]
    async fn discovery_keeps_codex_candidates_that_cannot_attach_yet() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
        hub.set_authority(
            crate::types::AuthorityId::parse("cloud:acct:ws").expect("authority"),
            ServiceMode::Cloud,
        )
        .expect("authority");
        hub.register_adapter(Arc::new(StaticCandidateAdapter {
            product: "codex",
            show_unavailable: true,
            candidates: vec![
                unavailable_candidate("codex-missing", "Codex", InstallState::NotInstalled, false),
                unavailable_candidate(
                    "codex-unsupported",
                    "Codex (unsupported)",
                    InstallState::Unsupported,
                    false,
                ),
            ],
        }))
        .expect("codex adapter");
        // DSH behavior is unchanged: a product it cannot attach to is hidden.
        hub.register_adapter(Arc::new(StaticCandidateAdapter {
            product: "dsh",
            show_unavailable: false,
            candidates: vec![unavailable_candidate(
                "dsh-missing",
                "DSH · web · :3080",
                InstallState::NotInstalled,
                false,
            )],
        }))
        .expect("dsh adapter");

        let found = hub.discover().await.expect("discover");
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|source| source.product_key == "codex"));
        let codex = found
            .iter()
            .find(|source| source.candidate.label == "Codex")
            .expect("managed codex candidate");
        assert_eq!(codex.candidate.install, InstallState::NotInstalled);
        assert!(!codex.candidate.live);
        assert!(found
            .iter()
            .any(|source| source.candidate.install == InstallState::Unsupported));
    }

    /// A live source the adapter reports as `Unsupported` must stay visible:
    /// that is how a running product in a repairable state (for example a DSH
    /// process in plugin `Conflict` or post-repair `Restart`) reaches Settings
    /// with its health and Repair/Restart action. Absent or unavailable
    /// non-live candidates keep being hidden for adapters that do not opt in.
    #[tokio::test]
    async fn discovery_keeps_live_unavailable_candidates_but_hides_offline_ones() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
        hub.set_authority(
            crate::types::AuthorityId::parse("cloud:acct:ws").expect("authority"),
            ServiceMode::Cloud,
        )
        .expect("authority");
        hub.register_adapter(Arc::new(StaticCandidateAdapter {
            product: "dsh",
            show_unavailable: false,
            candidates: vec![
                unavailable_candidate(
                    "dsh-live-conflict",
                    "DSH · conflict",
                    InstallState::Unsupported,
                    true,
                ),
                unavailable_candidate(
                    "dsh-live-restart",
                    "DSH · restart",
                    InstallState::Unsupported,
                    true,
                ),
                unavailable_candidate(
                    "dsh-offline-unsupported",
                    "DSH · offline unsupported",
                    InstallState::Unsupported,
                    false,
                ),
                unavailable_candidate(
                    "dsh-offline-missing",
                    "DSH · offline missing",
                    InstallState::NotInstalled,
                    false,
                ),
            ],
        }))
        .expect("dsh adapter");

        let found = hub.discover().await.expect("discover");
        let labels: Vec<_> = found
            .iter()
            .map(|source| source.candidate.label.as_str())
            .collect();
        assert_eq!(labels, ["DSH · conflict", "DSH · restart"]);
        assert!(found.iter().all(|source| source.candidate.live));
        assert!(found
            .iter()
            .all(|source| source.candidate.install == InstallState::Unsupported));
    }

    #[test]
    fn cloud_pairing_admits_and_registers_the_transport_peer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = Hub::open(HubConfig::new(dir.path())).expect("open hub");
        hub.set_authority(
            crate::types::AuthorityId::parse("cloud:acct:ws").expect("authority"),
            ServiceMode::Cloud,
        )
        .expect("authority");
        let device = DeviceId::parse("phone").expect("device");
        let key = [7u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN];
        let grant = hub.admit_cloud_paired(&device, &key).expect("admit");
        let peer = hub
            .transport_peer(&device)
            .expect("peer lookup")
            .expect("registered peer");
        assert_eq!(peer.0, key);
        assert_eq!(peer.1, grant.grant_id);
        let again = hub.admit_cloud_paired(&device, &key).expect("idempotent");
        assert_eq!(again.grant_id, grant.grant_id);
    }

    #[test]
    fn routed_approvals_project_public_ids_and_a_digest() {
        let row = crate::store::ApprovalRow {
            public_id: "0123456789abcdef0123456789abcdef".into(),
            registration: "reg".into(),
            incarnation: "inc".into(),
            public_session: "fedcba9876543210fedcba9876543210".into(),
            native_session: "native".into(),
            native_turn: None,
            native_id: "native-approval".into(),
            native_guard: "guard".into(),
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 3,
            expires_at_unix_ms: 42,
            retired: false,
            active: true,
            decision: None,
            outcome: None,
        };
        let approval = routed_approval(row.clone(), "instance-1".into()).unwrap();
        assert_eq!(
            approval.approval_id.as_str(),
            "0123456789abcdef0123456789abcdef"
        );
        assert_eq!(
            approval.session.as_str(),
            "fedcba9876543210fedcba9876543210"
        );
        assert_eq!(approval.version, 3);
        assert_eq!(approval.expires_at_unix_ms, 42);
        assert_eq!(approval.digest_hex.len(), 64);

        let mut invalid_approval = row.clone();
        invalid_approval.public_id = "invalid".into();
        assert!(matches!(
            routed_approval(invalid_approval, "instance-1".into()),
            Err(HubError::Store(crate::StoreError::Corrupt(_)))
        ));
        let mut invalid_session = row;
        invalid_session.public_session = "invalid".into();
        assert!(matches!(
            routed_approval(invalid_session, "instance-1".into()),
            Err(HubError::Store(crate::StoreError::Corrupt(_)))
        ));
    }

    #[test]
    fn routed_questions_reject_corrupt_aliases() {
        let row = crate::store::QuestionRow {
            public_id: "0123456789abcdef0123456789abcdef".into(),
            registration: "reg".into(),
            incarnation: "inc".into(),
            public_session: "fedcba9876543210fedcba9876543210".into(),
            native_session: "native".into(),
            native_turn: None,
            native_id: "native-question".into(),
            native_guard: "guard".into(),
            prompt: "Continue?".into(),
            options: Vec::new(),
            allows_free_text: true,
            answers: None,
            version: 2,
            expires_at_unix_ms: 42,
            retired: false,
            active: true,
            answered: false,
            outcome: None,
        };
        let question = routed_question(row.clone(), "fixture".into()).unwrap();
        assert_eq!(question.question_id.as_str(), row.public_id);
        assert_eq!(question.session.as_str(), row.public_session);
        for (question_id, session_id) in [
            ("invalid", row.public_session.as_str()),
            (row.public_id.as_str(), "invalid"),
        ] {
            let corrupt = crate::store::QuestionRow {
                public_id: question_id.into(),
                public_session: session_id.into(),
                ..row.clone()
            };
            assert!(matches!(
                routed_question(corrupt, "fixture".into()),
                Err(HubError::Store(crate::StoreError::Corrupt(_)))
            ));
        }
    }
}

#[cfg(test)]
mod answer_validation_tests {
    use super::*;

    fn options() -> Vec<crate::types::QuestionOption> {
        vec![crate::types::QuestionOption {
            id: "a".into(),
            label: "Alpha".into(),
        }]
    }

    #[test]
    fn free_text_requires_source_permission() {
        let answer = QuestionAnswer {
            selected: Vec::new(),
            free_text: Some("custom".into()),
        };
        assert!(!valid_answer(&options(), false, None, &answer));
        assert!(valid_answer(&options(), true, None, &answer));
    }

    #[test]
    fn selected_answers_must_match_known_options_and_counts() {
        let unknown = QuestionAnswer {
            selected: vec!["missing".into()],
            free_text: None,
        };
        assert!(!valid_answer(&options(), false, None, &unknown));
        let empty = QuestionAnswer {
            selected: Vec::new(),
            free_text: None,
        };
        assert!(!valid_answer(&options(), false, None, &empty));
        let wrong_count = QuestionAnswer {
            selected: vec!["a".into()],
            free_text: None,
        };
        assert!(!valid_answer(&options(), false, Some(2), &wrong_count));
        assert!(valid_answer(&options(), false, Some(1), &wrong_count));
    }

    #[test]
    fn denial_and_receipt_state_mappings_are_stable() {
        for (state, label) in [
            (JournalState::Admitted, "admitted"),
            (JournalState::Confirmed, "confirmed"),
            (JournalState::Rejected, "rejected"),
            (JournalState::Unknown, "unknown"),
            (JournalState::Denied, "denied"),
            (JournalState::FailedBeforeDispatch, "failed_before_dispatch"),
        ] {
            assert_eq!(state_label(state), label);
        }
        for (state, receipt) in [
            (JournalState::Admitted, ReceiptState::Admitted),
            (JournalState::Confirmed, ReceiptState::Confirmed),
            (JournalState::Rejected, ReceiptState::Rejected),
            (JournalState::Unknown, ReceiptState::Unknown),
            (JournalState::Denied, ReceiptState::Denied),
            (
                JournalState::FailedBeforeDispatch,
                ReceiptState::FailedBeforeDispatch,
            ),
        ] {
            assert_eq!(receipt_state(state), receipt);
        }
    }

    #[test]
    fn typed_denials_carry_their_stable_journal_label() {
        for (error, state, code, label) in [
            (
                HubError::Unsupported,
                JournalState::Rejected,
                Some(RejectCode::Unsupported),
                "capability_missing",
            ),
            (
                HubError::SelectionRequired,
                JournalState::Rejected,
                Some(RejectCode::InvalidRequest),
                "selection_required",
            ),
            (
                HubError::InstanceUnavailable,
                JournalState::Rejected,
                Some(RejectCode::NotFound),
                "instance_unavailable",
            ),
            (HubError::Closed, JournalState::Denied, None, "denied"),
        ] {
            assert_eq!(denial_for(&error), (state, code, label));
        }
    }

    #[test]
    fn native_outcomes_map_adapter_and_hub_errors() {
        let unsupported = NativeCallOutcome::from_error(AdapterError::Unsupported);
        assert!(matches!(
            unsupported,
            NativeCallOutcome::Rejected(RejectCode::Unsupported, _)
        ));
        let missing = NativeCallOutcome::from_error(AdapterError::CreatePresetNotFound);
        assert!(matches!(
            missing,
            NativeCallOutcome::Rejected(RejectCode::NotFound, _)
        ));
        let rejected =
            NativeCallOutcome::from_error(AdapterError::AttachmentRejected("fixture".into()));
        assert!(matches!(
            rejected,
            NativeCallOutcome::Rejected(RejectCode::ScopeDenied, _)
        ));
        let unauthorized = NativeCallOutcome::from_error(AdapterError::Unauthorized);
        assert_eq!(unauthorized.state(), JournalState::Rejected);
        let invalid =
            NativeCallOutcome::from_hub_error(&HubError::InvalidRequest("fixture".into()));
        assert!(matches!(
            invalid,
            NativeCallOutcome::Rejected(RejectCode::InvalidRequest, _)
        ));
        let scope = NativeCallOutcome::from_hub_error(&HubError::ScopeDenied);
        assert_eq!(scope.state(), JournalState::Rejected);
        let unknown = NativeCallOutcome::from_hub_error(&HubError::Closed);
        assert_eq!(unknown.state(), JournalState::Unknown);
        let denied = NativeCallOutcome::Value(ReceiptState::Denied, serde_json::json!({}));
        assert_eq!(denied.state(), JournalState::Denied);
        assert_eq!(
            NativeCallOutcome::Value(ReceiptState::Rejected, serde_json::json!({})).code(),
            Some(RejectCode::Internal)
        );
        assert_eq!(
            NativeCallOutcome::from(crate::ExecutionOutcome::Rejected {
                code: RejectCode::ScopeDenied,
                detail: "fixture".into(),
            })
            .state(),
            JournalState::Rejected
        );
        assert_eq!(
            NativeCallOutcome::from(crate::ExecutionOutcome::Unknown {
                detail: "fixture".into(),
            })
            .state(),
            JournalState::Unknown
        );
    }

    #[test]
    fn adapter_error_kinds_are_stable() {
        for (error, kind) in [
            (AdapterError::CreateWorkspaceNotFound, "not_found"),
            (AdapterError::CreatePresetNotFound, "not_found"),
            (AdapterError::Rejected(RejectCode::Conflict), "rejected"),
            (AdapterError::Transport("fixture".into()), "transport"),
            (AdapterError::Protocol("fixture".into()), "protocol"),
            (AdapterError::Unsupported, "unsupported"),
            (AdapterError::Unauthorized, "unauthorized"),
            (AdapterError::ResponseTooLarge, "payload_too_large"),
            (
                AdapterError::AttachmentRejected("fixture".into()),
                "attachment",
            ),
            (AdapterError::Internal("fixture".into()), "internal"),
        ] {
            assert_eq!(error_kind(&error), kind);
        }
    }

    #[test]
    fn handles_debug_without_exposing_stream_contents() {
        let (_sender, receiver) = tokio::sync::mpsc::channel(1);
        let handle = WatchHandle {
            baseline: None,
            events: receiver,
        };
        assert!(format!("{handle:?}").starts_with("WatchHandle"));
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        let debug = format!("{hub:?}");
        assert!(debug.starts_with("Hub"));
        assert!(debug.contains("closed: false"));
    }

    #[tokio::test]
    async fn reconcile_live_catalog_emits_only_when_session_state_changes() {
        use crate::synthetic::{session, SyntheticInstanceSpec};
        use crate::types::StoreKind;
        use crate::SyntheticAdapter;

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::parse("cloud:acct:ws").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        let idle = session("native-1", "One", true, true, None);
        let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "dsh-a",
            "DSH · web",
            "fp-a",
            StoreKind::Isolated,
        )
        .with_session(idle.clone())]));
        hub.register_adapter(adapter.clone()).unwrap();
        let source = hub.discover().await.unwrap().remove(0);
        let attached = hub.attach(&source).await.unwrap();
        hub.set_checked(&attached.public_id, true).unwrap();
        hub.refresh_inventory(&attached.public_id).await.unwrap();

        let mut catalog_rx = hub.subscribe_catalog_changes();

        // Unchanged poll emits no notification.
        assert!(!hub.reconcile_live_catalog().await);
        assert!(catalog_rx.try_recv().is_err());

        // External start (e.g. DSH Web) flips `running` to true -> notifies.
        let mut running = idle.clone();
        running.running = true;
        adapter.set_inventory("dsh-a", vec![running]);
        assert!(hub.reconcile_live_catalog().await);
        assert!(catalog_rx.try_recv().is_ok());

        let visible = hub.owner_sessions(&attached.public_id).unwrap();
        assert!(visible.sessions[0].running);

        // Steady running poll does not spam notifications.
        assert!(!hub.reconcile_live_catalog().await);
        assert!(catalog_rx.try_recv().is_err());

        // Source reports an open question/approval -> `needs_confirmation` flips to true.
        let mut waiting = idle.clone();
        waiting.running = true;
        waiting.needs_confirmation = true;
        adapter.set_inventory("dsh-a", vec![waiting]);
        assert!(hub.reconcile_live_catalog().await);
        assert!(catalog_rx.try_recv().is_ok());

        let visible = hub.owner_sessions(&attached.public_id).unwrap();
        assert!(visible.sessions[0].needs_confirmation);

        // Turn completes -> `running` and `needs_confirmation` flip back to false -> notifies again.
        adapter.set_inventory("dsh-a", vec![idle]);
        assert!(hub.reconcile_live_catalog().await);
        assert!(catalog_rx.try_recv().is_ok());

        let visible = hub.owner_sessions(&attached.public_id).unwrap();
        assert!(!visible.sessions[0].running);
        assert!(!visible.sessions[0].needs_confirmation);
    }

    #[tokio::test]
    async fn stale_but_available_inventory_retains_live_session_flags() {
        use crate::synthetic::{session, SyntheticInstanceSpec};
        use crate::types::StoreKind;
        use crate::SyntheticAdapter;

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        let authority = crate::AuthorityId::parse("cloud:acct:ws").unwrap();
        hub.set_authority(authority.clone(), ServiceMode::Cloud)
            .unwrap();
        let mut live = session("native-1", "Waiting", true, true, None);
        live.running = true;
        live.queued_prompts = 2;
        live.needs_confirmation = true;
        let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "dsh-a",
            "DSH · web",
            "fp-a",
            StoreKind::Isolated,
        )
        .with_session(live)]));
        hub.register_adapter(adapter).unwrap();
        let source = hub.discover().await.unwrap().remove(0);
        let attached = hub.attach(&source).await.unwrap();
        hub.set_checked(&attached.public_id, true).unwrap();
        hub.refresh_inventory(&attached.public_id).await.unwrap();
        let row = hub
            .store()
            .instance_by_public(authority.as_str(), &attached.public_id)
            .unwrap()
            .expect("attached row");
        hub.store()
            .set_inventory_state(authority.as_str(), &row, Availability::Stale)
            .unwrap();

        let visible = hub.owner_sessions(&attached.public_id).unwrap();
        assert_eq!(visible.availability, Availability::Stale);
        let visible = &visible.sessions[0];
        assert!(
            visible.running,
            "a stale-but-available Agent keeps running state"
        );
        assert_eq!(visible.queued_prompts, 2);
        assert!(
            visible.needs_confirmation,
            "a stale-but-available Agent keeps pending confirmation state"
        );
    }

    #[tokio::test]
    async fn reconcile_live_catalog_keeps_unobserved_pages_fresh() {
        use crate::synthetic::{session, InventoryMode, SyntheticInstanceSpec};
        use crate::types::StoreKind;
        use crate::SyntheticAdapter;

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::parse("cloud:acct:ws").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        let first = session("native-1", "One", true, true, None);
        let second = session("native-2", "Two", true, true, None);
        let third = session("native-3", "Three", true, true, None);
        let mut spec =
            SyntheticInstanceSpec::new("dsh-a", "DSH · web", "fp-a", StoreKind::Isolated);
        spec.sessions = vec![first.clone(), second.clone(), third.clone()];
        // First page holds two sessions, so `native-3` is only on page two.
        spec.inventory_mode = InventoryMode::Paged(2);
        let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
        hub.register_adapter(adapter.clone()).unwrap();
        let source = hub.discover().await.unwrap().remove(0);
        let attached = hub.attach(&source).await.unwrap();
        hub.set_checked(&attached.public_id, true).unwrap();

        let refresh = hub.refresh_inventory(&attached.public_id).await.unwrap();
        assert!(refresh.complete && refresh.replaced_membership);
        let before = hub.owner_sessions(&attached.public_id).unwrap();
        assert_eq!(
            before.sessions.len(),
            3,
            "the complete crawl sees all pages"
        );
        assert!(
            before.sessions.iter().all(|session| !session.stale),
            "a complete crawl confirms every page: {:?}",
            before.sessions
        );

        let mut catalog_rx = hub.subscribe_catalog_changes();

        // An unchanged first-page poll must not invalidate the catalog. Only
        // page one was fetched, so the unobserved tail page stays fresh.
        assert!(
            !hub.reconcile_live_catalog().await,
            "an unchanged multi-page inventory must not emit HostCatalogChanged"
        );
        assert!(catalog_rx.try_recv().is_err());
        let after = hub.owner_sessions(&attached.public_id).unwrap();
        assert_eq!(after.sessions.len(), 3);
        assert!(
            after.sessions.iter().all(|session| !session.stale),
            "an unobserved tail page must not flip stale: {:?}",
            after.sessions
        );

        // Repeating the unchanged poll stays quiet instead of alternating the
        // tail between fresh and stale on every reconciliation tick.
        assert!(!hub.reconcile_live_catalog().await);
        assert!(catalog_rx.try_recv().is_err());

        // A real page-one change is still detected and notified.
        let mut running = first;
        running.running = true;
        adapter.set_inventory("dsh-a", vec![running, second, third]);
        assert!(hub.reconcile_live_catalog().await);
        assert!(catalog_rx.try_recv().is_ok());
        let visible = hub.owner_sessions(&attached.public_id).unwrap();
        let changed = visible
            .sessions
            .iter()
            .find(|session| session.title == "One")
            .expect("first page session");
        assert!(changed.running);
        assert!(
            visible.sessions.iter().all(|session| !session.stale),
            "detecting a page-one change must leave the tail fresh: {:?}",
            visible.sessions
        );
    }

    #[tokio::test]
    async fn rejected_cold_first_page_never_promotes_an_unchecked_or_rechecked_instance() {
        use crate::synthetic::{session, InventoryMode, SyntheticInstanceSpec};
        use crate::types::StoreKind;
        use crate::SyntheticAdapter;

        for (name, recheck) in [("unchecked", false), ("rechecked", true)] {
            let dir = tempfile::tempdir().unwrap();
            let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
            let authority = crate::AuthorityId::parse("cloud:acct:ws").unwrap();
            hub.set_authority(authority.clone(), ServiceMode::Cloud)
                .unwrap();
            let idle = session("native-1", "One", true, true, None);
            let mut spec =
                SyntheticInstanceSpec::new("dsh-a", "DSH · web", "fp-a", StoreKind::Isolated)
                    .with_session(idle);
            spec.inventory_mode = InventoryMode::Partial;
            let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
            hub.register_adapter(adapter.clone()).unwrap();
            let source = hub.discover().await.unwrap().remove(0);
            let attached = hub.attach(&source).await.unwrap();
            hub.set_checked(&attached.public_id, true).unwrap();
            let row = hub
                .store()
                .instance_by_public(authority.as_str(), &attached.public_id)
                .unwrap()
                .expect("attached row");
            hub.store()
                .set_inventory_state(authority.as_str(), &row, Availability::Stale)
                .unwrap();

            let gate = crate::Gate::new();
            adapter.set_list_gate("dsh-a", Some(gate.clone()));
            let refresh = {
                let hub = hub.clone();
                let instance = attached.public_id.clone();
                tokio::spawn(async move { hub.refresh_inventory_first_page(&instance).await })
            };
            gate.wait_entered().await;
            hub.set_checked(&attached.public_id, false).unwrap();
            if recheck {
                hub.set_checked(&attached.public_id, true).unwrap();
            }
            gate.release();
            let result = refresh.await.unwrap().unwrap();
            assert_eq!(
                result.reason,
                if recheck {
                    "stale-generation"
                } else {
                    "unshared"
                },
                "{name}: the gated first page must be rejected"
            );
            let row = hub
                .store()
                .instance_by_public(authority.as_str(), &attached.public_id)
                .unwrap()
                .expect("row after refresh");
            assert_eq!(row.checked, recheck, "{name}: checked state");
            assert_eq!(
                row.availability,
                Availability::Stale,
                "{name}: a rejected first page must not promote the row to Online"
            );
        }
    }

    #[tokio::test]
    async fn applied_cold_first_page_computes_availability_once() {
        use crate::synthetic::{session, InventoryMode, SyntheticInstanceSpec};
        use crate::types::StoreKind;
        use crate::SyntheticAdapter;

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        let authority = crate::AuthorityId::parse("cloud:acct:ws").unwrap();
        hub.set_authority(authority.clone(), ServiceMode::Cloud)
            .unwrap();
        let idle = session("native-1", "One", true, true, None);
        let mut spec =
            SyntheticInstanceSpec::new("dsh-a", "DSH · web", "fp-a", StoreKind::Isolated)
                .with_session(idle);
        spec.inventory_mode = InventoryMode::Partial;
        let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
        hub.register_adapter(adapter.clone()).unwrap();
        let source = hub.discover().await.unwrap().remove(0);
        let attached = hub.attach(&source).await.unwrap();
        hub.set_checked(&attached.public_id, true).unwrap();

        let before_generation = hub.store().catalog_generation(authority.as_str()).unwrap();
        let before = hub
            .store()
            .instance_by_public(authority.as_str(), &attached.public_id)
            .unwrap()
            .expect("attached row");
        assert_eq!(before.availability, Availability::Online);
        assert!(!hub.inventory_present(&attached.public_id).unwrap());

        let refresh = hub
            .refresh_inventory_first_page(&attached.public_id)
            .await
            .unwrap();
        assert_eq!(refresh.reason, "partial");
        assert!(!refresh.replaced_membership);
        assert!(!refresh.complete);

        let after = hub
            .store()
            .instance_by_public(authority.as_str(), &attached.public_id)
            .unwrap()
            .expect("row after refresh");
        assert_eq!(after.availability, Availability::Online);
        let visible = hub.owner_sessions(&attached.public_id).unwrap();
        assert_eq!(visible.availability, Availability::Online);
        assert_eq!(visible.sessions.len(), 1);
        assert_eq!(
            hub.store().catalog_generation(authority.as_str()).unwrap(),
            before_generation,
            "an already-online row must be written Online once, not Stale then Online"
        );
    }

    #[tokio::test]
    async fn refresh_inventory_restarts_from_page_one_after_mid_crawl_stale_cursor() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        use crate::adapter::{
            AdapterError, AgentAdapter, AgentCandidate, AgentConnection, AttachedInstance,
            WatchStream,
        };
        use crate::synthetic::{session, InventoryMode, SyntheticInstanceSpec};
        use crate::types::{
            CapabilitySet, ExecutionOutcome, HistoryCursor, HistoryPage, InstanceIdentity,
            Interests, NativeCommand, NativeSessionId, RejectCode, RuntimeState, SessionPage,
            StoreKind,
        };
        use crate::SyntheticAdapter;

        struct StaleCursorOnceConnection {
            inner: Arc<dyn AgentConnection>,
            failed_once: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl AgentConnection for StaleCursorOnceConnection {
            fn identity(&self) -> &InstanceIdentity {
                self.inner.identity()
            }
            fn capabilities(&self) -> &CapabilitySet {
                self.inner.capabilities()
            }
            fn is_closed(&self) -> bool {
                self.inner.is_closed()
            }
            async fn probe_live(&self) -> bool {
                self.inner.probe_live().await
            }
            async fn list_sessions(
                &self,
                cursor: Option<String>,
            ) -> Result<SessionPage, AdapterError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if cursor.is_some() && !self.failed_once.swap(true, Ordering::SeqCst) {
                    return Err(AdapterError::Rejected(RejectCode::StaleTarget));
                }
                self.inner.list_sessions(cursor).await
            }
            async fn read_history(
                &self,
                session: &NativeSessionId,
                cursor: Option<HistoryCursor>,
                limit: usize,
            ) -> Result<HistoryPage, AdapterError> {
                self.inner.read_history(session, cursor, limit).await
            }
            async fn read_state(
                &self,
                session: &NativeSessionId,
            ) -> Result<RuntimeState, AdapterError> {
                self.inner.read_state(session).await
            }
            async fn watch(
                &self,
                session: &NativeSessionId,
                interests: Interests,
            ) -> Result<WatchStream, AdapterError> {
                self.inner.watch(session, interests).await
            }
            async fn execute(
                &self,
                command: NativeCommand,
            ) -> Result<ExecutionOutcome, AdapterError> {
                self.inner.execute(command).await
            }
        }

        struct StaleCursorOnceAdapter {
            inner: Arc<SyntheticAdapter>,
            failed_once: Arc<AtomicBool>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl AgentAdapter for StaleCursorOnceAdapter {
            fn product_key(&self) -> &'static str {
                self.inner.product_key()
            }
            async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
                self.inner.discover().await
            }
            async fn attach(
                &self,
                candidate: &crate::adapter::AgentCandidate,
            ) -> Result<AttachedInstance, AdapterError> {
                let mut attached = self.inner.attach(candidate).await?;
                attached.connection = Arc::new(StaleCursorOnceConnection {
                    inner: attached.connection,
                    failed_once: Arc::clone(&self.failed_once),
                    calls: Arc::clone(&self.calls),
                });
                Ok(attached)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
        let authority = crate::AuthorityId::parse("cloud:acct:ws").unwrap();
        hub.set_authority(authority.clone(), ServiceMode::Cloud)
            .unwrap();
        let mut spec =
            SyntheticInstanceSpec::new("dsh-a", "DSH · web", "fp-a", StoreKind::Isolated)
                .with_session(session("native-1", "One", true, true, None))
                .with_session(session("native-2", "Two", true, true, None));
        spec.inventory_mode = InventoryMode::Paged(1);
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter = Arc::new(StaleCursorOnceAdapter {
            inner: Arc::new(SyntheticAdapter::new(vec![spec])),
            failed_once: Arc::new(AtomicBool::new(false)),
            calls: Arc::clone(&calls),
        });
        hub.register_adapter(adapter).unwrap();
        let source = hub.discover().await.unwrap().remove(0);
        let attached = hub.attach(&source).await.unwrap();
        hub.set_checked(&attached.public_id, true).unwrap();

        let refresh = hub.refresh_inventory(&attached.public_id).await.unwrap();
        assert!(refresh.complete);
        assert!(refresh.replaced_membership);
        assert_eq!(refresh.pages, 2);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "page 1, stale page 2, then clean page 1 + page 2"
        );
        let row = hub
            .store()
            .instance_by_public(authority.as_str(), &attached.public_id)
            .unwrap()
            .expect("refreshed row");
        assert_eq!(row.availability, Availability::Online);
        let visible = hub.owner_sessions(&attached.public_id).unwrap();
        assert_eq!(visible.sessions.len(), 2);
    }
}
