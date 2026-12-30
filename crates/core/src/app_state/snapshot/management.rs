//! Model catalog, session management, and attachment transfer snapshot types.

use serde::{Deserialize, Serialize};

use super::{
    AgentAvailability, AppCommandView, LoadStatus, RetainedMutationKind, SessionRef, SessionStatus,
};
use crate::app_state::error::AppError;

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

/// One model row inside a provider group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ModelPickerModelView {
    pub provider: String,
    pub provider_name: String,
    pub model: String,
    pub model_name: String,
    pub efforts: Vec<AppModelEffortView>,
    pub default_effort: String,
    /// Matches the catalog's source default.
    pub is_default: bool,
    /// Matches the model the next turn will use.
    pub is_effective: bool,
    /// The display name is shared by more than one provider.
    pub disambiguate_provider: bool,
}

/// One provider group the model picker renders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ModelPickerGroupView {
    pub id: String,
    pub name: String,
    /// The group contains the model the next turn will use.
    pub is_effective: bool,
    pub models: Vec<ModelPickerModelView>,
}

/// Resolved badge describing the model the next turn will use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct EffectiveModelView {
    pub provider: String,
    pub provider_name: Option<String>,
    pub model: String,
    pub model_name: String,
    pub effort: Option<String>,
    pub effort_name: Option<String>,
    /// The display name is shared by more than one provider.
    pub disambiguate_provider: bool,
    /// The source fell back to its default instead of an explicit choice.
    pub is_fallback: bool,
    /// A selection is pending in the source.
    pub pending: bool,
}

/// Whole model picker projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ModelPickerView {
    pub groups: Vec<ModelPickerGroupView>,
    pub effective: Option<EffectiveModelView>,
    pub failures: Vec<AppModelProviderFailureView>,
    /// Provider names are meaningful only when more than one group or a
    /// failed provider is visible.
    pub show_groups: bool,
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
    /// Typed mirror of [`crate::api::SourceAvailability`]; `availability` stays
    /// the legacy string field.
    #[serde(default)]
    pub availability_kind: AgentAvailability,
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
            availability: value.availability.as_str().to_owned(),
            availability_kind: value.availability.into(),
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

/// A confirmed create/fork result retained independently of the currently
/// inspected management scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppRetainedMutation {
    /// `create` or `fork`.
    pub kind: String,
    /// Typed projection of [`Self::kind`].
    #[serde(default)]
    pub mutation: RetainedMutationKind,
    pub host_id: String,
    pub session_id: String,
}

/// High-level presentation state of the composer model badge, projected by Core
/// from the scoped session's effective model and load lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
#[serde(rename_all = "snake_case")]
pub enum ModelBadgeState {
    /// No model is known yet and the initial read has not settled.
    #[default]
    Loading,
    /// An effective model is known (from live state or local cache).
    Known,
    /// The session model read settled successfully with no effective model.
    Unselected,
    /// No effective model is known and loading the model or catalog failed.
    Failed,
}

/// Session-scoped inspection projection (details/model picker) keyed by the
/// inspected session, independent of the active open conversation's scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppSessionInspection {
    pub session: SessionRef,
    /// Complete display projection for the details sheet.
    #[serde(default)]
    pub display: AppSessionDisplay,
    pub details: Option<AppSessionDetail>,
    pub details_status: LoadStatus,
    pub details_error: Option<AppError>,
    pub catalog: Option<AppModelCatalogView>,
    pub catalog_status: LoadStatus,
    pub catalog_error: Option<AppError>,
    pub picker: Option<ModelPickerView>,
    pub effective_model: Option<EffectiveModelView>,
    #[serde(default)]
    pub model_badge_state: ModelBadgeState,
    pub session_model: Option<AppSessionModelView>,
    pub session_model_status: LoadStatus,
    pub session_model_error: Option<AppError>,
    pub selection: ModelSelectionView,
}

/// Complete display projection for the session details page.
///
/// Core resolves every field the details sheet used to join from the session
/// list, the shell Hosts and the Agent catalog. The precedence matches what the
/// sheet rendered before: the visible switcher row wins; title, cwd, origin and
/// timestamps fall back to the authoritative detail read; and the Agent name
/// falls back to the checked Agent catalog through the visible row's instance.
/// `status` and `instance_id` are row-only, so a session hidden by the current
/// filter renders `Idle` with no Agent name instead of re-deriving them from the
/// detail read. Empty strings mean "Core has none", so the shell only
/// substitutes its localized copy.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppSessionDisplay {
    /// Resolved session title.
    pub title: String,
    /// Host display name, falling back to the Host id.
    pub host_name: String,
    /// Agent display name, when the visible row or the catalog resolves one.
    pub agent_name: Option<String>,
    /// Absolute working directory.
    pub cwd: String,
    /// Creating Agent instance id, from the visible switcher row.
    pub instance_id: String,
    /// Agent origin, falling back to the detail read's origin.
    pub origin: String,
    /// Parent session id of a forked session, from the detail read.
    pub parent_session_id: String,
    /// Single status badge for the details sheet.
    pub status: SessionStatus,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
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
    /// Resolved active model badge, available even before the catalog loads.
    pub effective_model: Option<EffectiveModelView>,
    /// High-level presentation state of the composer model badge.
    #[serde(default)]
    pub model_badge_state: ModelBadgeState,
    /// Passive session model observation for the scoped session.
    pub session_model: Option<AppSessionModelView>,
    pub session_model_status: LoadStatus,
    pub session_model_error: Option<AppError>,
    pub selection: ModelSelectionView,
    pub create: CreateSessionView,
    pub fork: ForkSessionView,
    /// Last confirmed create/fork result, independent of the inspected scope.
    pub retained_mutation: Option<AppRetainedMutation>,
    /// Independently keyed details/model inspection projection.
    pub inspection: Option<AppSessionInspection>,
    /// Last loaded summary for the inspected session.
    ///
    /// Kept as a legacy mirror of `inspection.details` for shells that have
    /// not moved to the session-keyed inspection projection yet.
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
    /// The automatic-download policy decided not to fetch this occurrence (it
    /// exceeds the current network tier's budget); the shell shows a download
    /// capsule and asks for it explicitly.
    NeedsManualDownload,
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Why a transfer was requested. Automatic viewport prefetch and an explicit
/// user tap share one queue but are cancelled differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum TransferOrigin {
    /// An explicit user request: it bypasses the tier threshold and is never
    /// cancelled by leaving the viewport.
    #[default]
    Manual,
    /// A viewport prefetch scheduled by the automatic-download policy.
    Auto,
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
    /// Stable Host content key that identifies the cached bytes. Empty when the
    /// Host did not provide one; the occurrence reference is then the key.
    #[serde(default)]
    pub cache_key: String,
    /// Why this transfer was requested.
    #[serde(default)]
    pub origin: TransferOrigin,
    pub session: SessionRef,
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
    /// Generation of the download task this transfer describes. An export
    /// outcome is accepted only for the transfer generation it was reported
    /// against.
    #[serde(default)]
    pub generation: u64,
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
