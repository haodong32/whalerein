//! Stable Core-facing domain types.
//!
//! These types are not HTTP DTOs. They are the projection that CLI and future
//! bindings consume, so proto changes stay inside Core.

use serde::{Deserialize, Serialize};

/// Explicit wire label for an enum projection.
///
/// A value this build does not know becomes `UNKNOWN_ENUM_<number>` instead of
/// the zero value, so a newer peer is visible instead of being rendered as a
/// valid unspecified value. This is the Core side of the unknown-enum policy in
/// `proto/v1/WIRE.md`.
fn enum_label<E>(value: i32, known_name: impl Fn(E) -> &'static str) -> String
where
    E: TryFrom<i32>,
{
    match E::try_from(value) {
        Ok(known) => known_name(known).to_owned(),
        Err(_) => format!("UNKNOWN_ENUM_{value}"),
    }
}

/// Delivery choice for a new user message.
///
/// The wire enum stays behind the protocol boundary; callers choose a Core
/// value and unknown peers are rejected before submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    StartIfIdle,
    EnqueueAfterRun,
    Steer,
}

impl DeliveryMode {
    pub fn as_str_name(self) -> &'static str {
        match self {
            Self::StartIfIdle => "START_IF_IDLE",
            Self::EnqueueAfterRun => "ENQUEUE_AFTER_RUN",
            Self::Steer => "STEER",
        }
    }
}

impl From<DeliveryMode> for whalerein_proto::DeliveryMode {
    fn from(value: DeliveryMode) -> Self {
        match value {
            DeliveryMode::StartIfIdle => Self::StartIfIdle,
            DeliveryMode::EnqueueAfterRun => Self::EnqueueAfterRun,
            DeliveryMode::Steer => Self::Steer,
        }
    }
}

/// A question phase the client can act on without reading the wire enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuestionPhase {
    Open,
    Continued,
    Settled,
    ReplyQueued,
}

impl QuestionPhase {
    /// Parse one wire phase label. Unknown or unavailable phases return `None`.
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "QUESTION_OPEN" => Some(Self::Open),
            "QUESTION_CONTINUED" => Some(Self::Continued),
            "QUESTION_SETTLED" => Some(Self::Settled),
            "QUESTION_REPLY_QUEUED" => Some(Self::ReplyQueued),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "QUESTION_OPEN",
            Self::Continued => "QUESTION_CONTINUED",
            Self::Settled => "QUESTION_SETTLED",
            Self::ReplyQueued => "QUESTION_REPLY_QUEUED",
        }
    }

    pub fn is_answerable(self) -> bool {
        matches!(self, Self::Open | Self::Continued)
    }

    pub fn receipt_phase(self) -> &'static str {
        match self {
            Self::Open => "QUESTION_SETTLED",
            _ => "QUESTION_REPLY_QUEUED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnlineStatus {
    Received,
    HostOffline,
    Rejected,
    HostAccepted,
    Succeeded,
    Failed,
    Unknown,
}

impl OnlineStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::HostOffline => "host_offline",
            Self::Rejected => "rejected",
            Self::HostAccepted => "host_accepted",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::HostOffline | Self::Rejected | Self::Succeeded | Self::Failed | Self::Unknown
        )
    }

    pub fn from_proto(value: i32) -> Option<Self> {
        use whalerein_proto::OnlineStatus as Proto;
        Some(match Proto::try_from(value).ok()? {
            Proto::Received => Self::Received,
            Proto::HostOffline => Self::HostOffline,
            Proto::Rejected => Self::Rejected,
            Proto::HostAccepted => Self::HostAccepted,
            Proto::Succeeded => Self::Succeeded,
            Proto::Failed => Self::Failed,
            Proto::Unknown => Self::Unknown,
            Proto::Unspecified => return None,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub host_id: String,
    pub display_name: String,
    pub agent_count: u32,
    pub connected_clients: u32,
    pub summary_observed_at_unix_ms: i64,
    pub summary_stale: bool,
    pub online: bool,
    pub protocol_version: u32,
    pub fingerprint: String,
}

impl From<whalerein_proto::HostInfo> for HostInfo {
    fn from(value: whalerein_proto::HostInfo) -> Self {
        Self {
            host_id: value.host_id,
            display_name: value.display_name,
            agent_count: value.agent_count,
            connected_clients: value.connected_clients,
            summary_observed_at_unix_ms: value.summary_observed_at_unix_ms,
            summary_stale: value.summary_stale,
            online: value.online,
            protocol_version: value.protocol_version,
            fingerprint: value.fingerprint,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalInfo {
    pub approval_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    #[serde(with = "hex_bytes")]
    pub digest: Vec<u8>,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub state: String,
    pub decision: String,
    /// Opaque public instance id that owns this native approval. Empty means
    /// the Host predates the routed contract.
    #[serde(default)]
    pub instance_id: String,
    /// Bounded, credential-masked review fact projected by the Host.
    ///
    /// Empty means the Host supplied no such fact. Clients render the value
    /// as-is and never reconstruct it from the tool name, reason or raw
    /// arguments.
    #[serde(default)]
    pub review_action: String,
    /// Bounded, credential-masked review fact projected by the Host.
    #[serde(default)]
    pub review_target: String,
    /// Bounded, credential-masked review fact projected by the Host.
    #[serde(default)]
    pub review_impact: String,
    /// Lowercase review availability token: `complete`, `incomplete` or
    /// `unavailable`.
    ///
    /// An absent, unknown or unspecified wire value maps to `unavailable` so
    /// a client fails closed instead of presenting the review as complete.
    #[serde(default = "unavailable_review_availability")]
    pub review_availability: String,
}

/// Safe default for a review availability this build cannot establish.
pub(crate) fn unavailable_review_availability() -> String {
    "unavailable".to_owned()
}

impl From<whalerein_proto::Approval> for ApprovalInfo {
    fn from(value: whalerein_proto::Approval) -> Self {
        Self {
            approval_id: value.approval_id,
            session_id: value.session_id,
            tool_name: value.tool_name,
            call_id: value.call_id,
            reason: value.reason,
            digest: value.digest,
            version: value.version,
            expires_at_unix_ms: value.expires_at_unix_ms,
            state: enum_label::<whalerein_proto::ApprovalState>(value.state, |state| {
                state.as_str_name()
            }),
            decision: enum_label::<whalerein_proto::ApprovalDecision>(value.decision, |decision| {
                decision.as_str_name()
            }),
            instance_id: value.instance_id,
            review_action: value.review_action,
            review_target: value.review_target,
            review_impact: value.review_impact,
            review_availability: crate::conversation::review_availability_token(
                value.review_availability,
            )
            .to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionCapabilities {
    pub history: bool,
    pub resumable_history: bool,
    pub live_text: bool,
    pub interrupt: bool,
    pub approvals: bool,
    #[serde(default)]
    pub live_reasoning: bool,
    #[serde(default)]
    pub tool_activity: bool,
    #[serde(default)]
    pub conversation_notices: bool,
    #[serde(default)]
    pub attachments: bool,
    #[serde(default)]
    pub history_page: bool,
    #[serde(default)]
    pub history_exact: bool,
    #[serde(default)]
    pub send_followup: bool,
    pub delivery_modes: Vec<String>,
    #[serde(default)]
    pub model_selection: bool,
    #[serde(default)]
    pub pending_queue_read: bool,
    #[serde(default)]
    pub pending_queue_edit: bool,
    #[serde(default)]
    pub pending_queue_remove: bool,
    #[serde(default)]
    pub pending_queue_steer: bool,
    #[serde(default)]
    pub questions_read: bool,
    #[serde(default)]
    pub questions_answer_open: bool,
    #[serde(default)]
    pub questions_answer_continued: bool,
    #[serde(default)]
    pub session_fork: bool,
}
impl From<whalerein_proto::SourceCapabilities> for SessionCapabilities {
    fn from(c: whalerein_proto::SourceCapabilities) -> Self {
        Self {
            history: c.history,
            resumable_history: c.resumable_history,
            live_text: c.live_text,
            interrupt: c.interrupt,
            approvals: c.approvals,
            live_reasoning: c.live_reasoning,
            tool_activity: c.tool_activity,
            conversation_notices: c.conversation_notices,
            attachments: c.attachments,
            history_page: c.history_page,
            history_exact: c.history_exact,
            send_followup: c.send_followup,
            model_selection: c.model_selection,
            pending_queue_read: c.pending_queue_read,
            pending_queue_edit: c.pending_queue_edit,
            pending_queue_remove: c.pending_queue_remove,
            pending_queue_steer: c.pending_queue_steer,
            questions_read: c.questions_read,
            questions_answer_open: c.questions_answer_open,
            questions_answer_continued: c.questions_answer_continued,
            session_fork: c.session_fork,
            delivery_modes: c
                .delivery_modes
                .into_iter()
                .filter_map(|mode| {
                    whalerein_proto::DeliveryMode::try_from(mode)
                        .ok()
                        .map(|m| m.as_str_name().to_owned())
                })
                .collect(),
        }
    }
}
impl From<SessionCapabilities> for whalerein_proto::SourceCapabilities {
    fn from(c: SessionCapabilities) -> Self {
        Self {
            history: c.history,
            resumable_history: c.resumable_history,
            live_text: c.live_text,
            interrupt: c.interrupt,
            approvals: c.approvals,
            live_reasoning: c.live_reasoning,
            tool_activity: c.tool_activity,
            conversation_notices: c.conversation_notices,
            attachments: c.attachments,
            history_page: c.history_page,
            history_exact: c.history_exact,
            send_followup: c.send_followup,
            model_selection: c.model_selection,
            pending_queue_read: c.pending_queue_read,
            pending_queue_edit: c.pending_queue_edit,
            pending_queue_remove: c.pending_queue_remove,
            pending_queue_steer: c.pending_queue_steer,
            questions_read: c.questions_read,
            questions_answer_open: c.questions_answer_open,
            questions_answer_continued: c.questions_answer_continued,
            session_fork: c.session_fork,
            delivery_modes: c
                .delivery_modes
                .iter()
                .filter_map(|mode| {
                    whalerein_proto::DeliveryMode::from_str_name(mode).map(|m| m as i32)
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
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
    pub history_cursor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_capabilities: Option<SessionCapabilities>,
    pub queued_prompts: u32,
    /// The source's own default listing hides this Session; it is still listed
    /// here so a client can offer an archived view.
    pub archived: bool,
    /// Opaque public instance id that owns this session. It is origin metadata
    /// only: the cache key stays `(host_id, session_id)`.
    #[serde(default)]
    pub instance_id: String,
}

impl From<whalerein_proto::SessionSummary> for SessionSummary {
    fn from(value: whalerein_proto::SessionSummary) -> Self {
        Self {
            session_id: value.session_id,
            title: value.title,
            cwd: value.cwd,
            created_at_unix_ms: value.created_at_unix_ms,
            updated_at_unix_ms: value.updated_at_unix_ms,
            running: value.running,
            agent_available: value.agent_available,
            blank: value.blank,
            parent_session_id: value.parent_session_id,
            origin: value.origin,
            history_cursor: value.history_cursor,
            source_capabilities: value.source_capabilities.map(Into::into),
            queued_prompts: value.queued_prompts,
            archived: value.archived,
            instance_id: value.instance_id,
        }
    }
}

impl From<SessionSummary> for whalerein_proto::SessionSummary {
    fn from(value: SessionSummary) -> Self {
        Self {
            session_id: value.session_id,
            title: value.title,
            cwd: value.cwd,
            created_at_unix_ms: value.created_at_unix_ms,
            updated_at_unix_ms: value.updated_at_unix_ms,
            running: value.running,
            agent_available: value.agent_available,
            blank: value.blank,
            parent_session_id: value.parent_session_id,
            origin: value.origin,
            history_cursor: value.history_cursor,
            queued_prompts: value.queued_prompts,
            source_capabilities: value.source_capabilities.map(Into::into),
            archived: value.archived,
            instance_id: value.instance_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionList {
    pub sessions: Vec<SessionSummary>,
    pub source: String,
    pub complete: bool,
}

impl SessionList {
    pub fn from_proto(value: whalerein_proto::SessionList, source: &str, complete: bool) -> Self {
        Self {
            sessions: value.sessions.into_iter().map(Into::into).collect(),
            source: source.to_owned(),
            complete,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCapabilities {
    pub model_catalog: bool,
    pub model_read: bool,
}
impl From<whalerein_proto::HostCapabilities> for HostCapabilities {
    fn from(value: whalerein_proto::HostCapabilities) -> Self {
        Self {
            model_catalog: value.model_catalog,
            model_read: value.model_read,
        }
    }
}

/// Per-instance presence advertised for one authorized device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceAvailability {
    /// A value this build cannot classify. Never claims reachability.
    #[default]
    Unspecified,
    Online,
    Offline,
    /// Reachable, but its last inventory was incomplete or a fence advanced.
    Stale,
}

impl SourceAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Stale => "stale",
        }
    }
}

impl From<whalerein_proto::SourceAvailability> for SourceAvailability {
    fn from(value: whalerein_proto::SourceAvailability) -> Self {
        match value {
            whalerein_proto::SourceAvailability::SourceOnline => Self::Online,
            whalerein_proto::SourceAvailability::SourceOffline => Self::Offline,
            whalerein_proto::SourceAvailability::SourceStale => Self::Stale,
            whalerein_proto::SourceAvailability::Unspecified => Self::Unspecified,
        }
    }
}

/// One logical Agent in the Host catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInstance {
    /// Stable Host-owned Agent id scoped to its authority.
    pub agent_id: String,
    /// Product presentation key. Routing never dispatches on it.
    pub product: String,
    pub name: String,
    pub profile: String,
    pub status: String,
    pub conflict: bool,
    pub sessions: u64,
    pub clients: u64,
    pub last_seen_unix_ms: i64,
    pub current_instance_id: Option<String>,
    pub availability: SourceAvailability,
    pub capabilities: SessionCapabilities,
    pub checked: bool,
    /// Presentation-only store scope: `isolated` or `shared`.
    pub store_scope: String,
}

impl SourceInstance {
    /// An instance a new routed operation may use without another prompt.
    #[must_use]
    pub fn eligible(&self) -> bool {
        !self.conflict && self.checked && self.availability == SourceAvailability::Online
    }
}

impl From<whalerein_proto::SourceInstance> for SourceInstance {
    fn from(value: whalerein_proto::SourceInstance) -> Self {
        Self {
            agent_id: value.agent_id,
            product: value.product,
            name: value.name,
            profile: value.profile,
            status: value.status,
            conflict: value.conflict,
            sessions: value.sessions,
            clients: value.clients,
            last_seen_unix_ms: value.last_seen_unix_ms,
            current_instance_id: value.current_instance_id,
            availability: SourceAvailability::from(
                whalerein_proto::SourceAvailability::try_from(value.availability)
                    .unwrap_or_default(),
            ),
            capabilities: value
                .capabilities
                .map(SessionCapabilities::from)
                .unwrap_or_default(),
            checked: value.checked,
            store_scope: value.store_scope,
        }
    }
}

/// The checked source set for one authority at one visibility generation.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourceCatalog {
    /// Advances when the checked set or an instance incarnation changes.
    pub visibility_generation: u64,
    pub instances: Vec<SourceInstance>,
    /// Routed-source contract version the Host negotiated.
    pub routing_version: u32,
}

impl SourceCatalog {
    #[must_use]
    pub fn instance(&self, instance_id: &str) -> Option<&SourceInstance> {
        self.instances
            .iter()
            .find(|instance| instance.agent_id == instance_id)
    }

    /// Resolve a stable Agent ID or an exact, unique display name.
    pub fn resolve_agent(&self, selector: &str) -> crate::api::CoreResult<&SourceInstance> {
        if let Some(instance) = self.instance(selector) {
            return Ok(instance);
        }
        let mut matches = self.instances.iter().filter(|entry| entry.name == selector);
        let first = matches.next().ok_or_else(|| {
            crate::CoreError::NotFound("Agent is absent from the Host catalog".into())
        })?;
        let candidates: Vec<_> = std::iter::once(first).chain(matches).take(4).collect();
        if candidates.len() > 1 {
            return Err(crate::CoreError::SelectionRequired {
                candidates: candidates
                    .iter()
                    .map(|entry| {
                        entry
                            .agent_id
                            .chars()
                            .filter(|character| !character.is_control())
                            .take(64)
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        }
        Ok(first)
    }

    /// Instances a routed operation may use without an explicit selector.
    #[must_use]
    pub fn eligible(&self) -> Vec<&SourceInstance> {
        self.instances
            .iter()
            .filter(|instance| instance.eligible())
            .collect()
    }
}

impl From<whalerein_proto::SourceCatalog> for SourceCatalog {
    fn from(value: whalerein_proto::SourceCatalog) -> Self {
        Self {
            visibility_generation: value.visibility_generation,
            instances: value.instances.into_iter().map(Into::into).collect(),
            routing_version: value.routing_version,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}
impl From<whalerein_proto::ModelChoice> for ModelChoice {
    fn from(value: whalerein_proto::ModelChoice) -> Self {
        Self {
            provider: value.provider,
            model: value.model,
            effort: value.effort,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEffort {
    pub id: String,
    pub name: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    pub name: String,
    pub efforts: Vec<ModelEffort>,
    pub default_effort: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProvider {
    pub id: String,
    pub name: String,
    pub models: Vec<ModelEntry>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProviderFailure {
    pub id: String,
    pub name: String,
    pub code: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalog {
    pub default_selection: Option<ModelChoice>,
    pub groups: Vec<ModelProvider>,
    pub failures: Vec<ModelProviderFailure>,
    pub effect_scope: String,
    pub complete: bool,
}
impl ModelCatalog {
    /// Resolve the effective reasoning effort for one model choice: use the
    /// explicit override when present, otherwise fall back to the model's
    /// catalog `default_effort`.
    pub fn effective_effort<'a>(&'a self, choice: &'a ModelChoice) -> Option<&'a str> {
        if let Some(effort) = choice.effort.as_deref().filter(|value| !value.is_empty()) {
            return Some(effort);
        }
        self.groups
            .iter()
            .find(|group| group.id == choice.provider)
            .and_then(|group| group.models.iter().find(|model| model.id == choice.model))
            .map(|model| model.default_effort.as_str())
            .filter(|value| !value.is_empty())
    }
}
impl From<whalerein_proto::ModelCatalog> for ModelCatalog {
    fn from(value: whalerein_proto::ModelCatalog) -> Self {
        Self {
            default_selection: value.default_selection.map(Into::into),
            effect_scope: value.effect_scope,
            complete: value.complete,
            groups: value
                .groups
                .into_iter()
                .map(|group| ModelProvider {
                    id: group.id,
                    name: group.name,
                    models: group
                        .models
                        .into_iter()
                        .map(|model| ModelEntry {
                            id: model.id,
                            name: model.name,
                            efforts: model
                                .efforts
                                .into_iter()
                                .map(|effort| ModelEffort {
                                    id: effort.id,
                                    name: effort.name,
                                })
                                .collect(),
                            default_effort: model.default_effort,
                        })
                        .collect(),
                })
                .collect(),
            failures: value
                .failures
                .into_iter()
                .map(|failure| ModelProviderFailure {
                    id: failure.id,
                    name: failure.name,
                    code: enum_label::<whalerein_proto::ErrorCode>(failure.code, |code| {
                        code.as_str_name()
                    }),
                })
                .collect(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModel {
    pub pending: Option<ModelChoice>,
    pub last_used: Option<ModelChoice>,
    pub default_selection: Option<ModelChoice>,
    pub default_is_fallback: bool,
    pub next: Option<ModelChoice>,
    pub pending_known: bool,
}
impl SessionModel {
    /// Selection the next turn uses: the explicit session `next` choice, or
    /// `default_selection` when the source falls back to its default.
    pub fn effective_choice(&self) -> Option<&ModelChoice> {
        self.next.as_ref().or_else(|| {
            self.default_is_fallback
                .then_some(self.default_selection.as_ref())
                .flatten()
        })
    }
}
impl From<whalerein_proto::SessionModel> for SessionModel {
    fn from(value: whalerein_proto::SessionModel) -> Self {
        Self {
            pending: value.pending.map(Into::into),
            last_used: value.last_used.map(Into::into),
            default_selection: value.default_selection.map(Into::into),
            default_is_fallback: value.default_is_fallback,
            next: value.next.map(Into::into),
            pending_known: value.pending_known,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionReceipt {
    pub selected: Option<ModelChoice>,
    pub effect_scope: String,
    pub default_persistence: String,
}
impl From<whalerein_proto::ModelSelectionReceipt> for ModelSelectionReceipt {
    fn from(value: whalerein_proto::ModelSelectionReceipt) -> Self {
        Self {
            selected: value.selected.map(Into::into),
            effect_scope: value.effect_scope,
            default_persistence: value.default_persistence,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleReceipt {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub operation: String,
    pub disposition: String,
    pub warning_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconcile_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CreateSessionInput {
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
    pub agent_preset: Option<String>,
    pub preferred_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandHandle {
    pub request_id: String,
    pub command_id: String,
    pub status: OnlineStatus,
    pub message_id: Option<String>,
    pub delivery_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelectionReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_receipt: Option<LifecycleReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_receipt: Option<QuestionReceiptInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionReceiptInfo {
    pub batch_id: String,
    pub phase: String,
}

/// Local command counts that survive the CLI process. `non_terminal` is the
/// number of commands still `received` or `host_accepted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDiagnostics {
    pub non_terminal: u64,
    pub unknown: u64,
}

/// The runtime snapshot wire shape this Core build understands.
///
/// This mirrors the Host's `SNAPSHOT_SCHEMA_VERSION`. Core validates the field
/// it receives instead of decoding an unknown shape into its own defaults.
pub const RUNTIME_SNAPSHOT_SCHEMA_VERSION: u32 = 2;

/// One canonical, display-safe snapshot of the Host runtime.
///
/// This is the Host's own diagnostics view, not a client reconstruction: Core
/// decodes the exact document the Host serves and never probes sources,
/// directories or connections to fill its fields. The state fields stay as
/// strings so a newer Host can add a state without making an older doctor
/// unable to read every other section. The document's `schema_version` must
/// equal [`RUNTIME_SNAPSHOT_SCHEMA_VERSION`]; a different shape is a protocol
/// incompatibility, not a usable snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeSnapshot {
    pub schema_version: u32,
    pub generated_at_unix_ms: i64,
    #[serde(default)]
    pub connected_clients: u64,
    #[serde(default)]
    pub started_at_unix_ms: i64,
    pub build: RuntimeBuild,
    pub cloud: RuntimeCloud,
    #[serde(default)]
    pub sources: Vec<RuntimeSource>,
    #[serde(default)]
    pub channels: Vec<RuntimeChannel>,
    #[serde(default)]
    pub watches: Vec<RuntimeWatch>,
    #[serde(default)]
    pub recent_errors: Vec<RuntimeError>,
}

impl RuntimeSnapshot {
    /// Whole seconds since the Host process started, when the Host sampled it.
    #[must_use]
    pub fn uptime_seconds(&self) -> Option<u64> {
        if self.started_at_unix_ms <= 0 {
            return None;
        }
        let elapsed = self
            .generated_at_unix_ms
            .saturating_sub(self.started_at_unix_ms);
        u64::try_from(elapsed / 1000).ok()
    }

    /// Decode the Host document and redact every free-form field.
    ///
    /// The Host already redacts its snapshot; this is defense in depth for a
    /// remote peer and for a peer running an older or unexpected build. A
    /// document whose `schema_version` is not
    /// [`RUNTIME_SNAPSHOT_SCHEMA_VERSION`] is rejected: decoding an unknown
    /// shape with defaults would silently accept an incompatible diagnostics
    /// contract.
    pub fn from_wire_json(input: &str) -> Result<Self, serde_json::Error> {
        let mut snapshot: Self = serde_json::from_str(input)?;
        if snapshot.schema_version != RUNTIME_SNAPSHOT_SCHEMA_VERSION {
            return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                "unsupported runtime snapshot schema version {}",
                snapshot.schema_version
            )));
        }
        snapshot.redact();
        Ok(snapshot)
    }

    fn redact(&mut self) {
        use crate::diagnostics::redact::redact_text;
        // The build identity is Host-supplied text even though a well-behaved
        // Host fills it from compile-time constants. A foreign or older peer
        // can put a broker URL, an authorization header or a path-shaped
        // secret here, and every captured and exported document includes it.
        self.build.name = redact_text(&self.build.name);
        self.build.version = redact_text(&self.build.version);
        self.build.target = redact_text(&self.build.target);
        self.build.profile = redact_text(&self.build.profile);
        if let Some(git_commit) = self.build.git_commit.as_mut() {
            *git_commit = redact_text(git_commit);
        }
        self.cloud.state = redact_text(&self.cloud.state);
        if let Some(authority) = self.cloud.authority.as_mut() {
            *authority = redact_text(authority);
        }
        if let Some(error) = self.cloud.last_error.as_mut() {
            error.redact();
        }
        for source in &mut self.sources {
            source.product = redact_text(&source.product);
            source.label = redact_text(&source.label);
            source.state = redact_text(&source.state);
            source.status = redact_text(&source.status);
            if let Some(error) = source.last_error.as_mut() {
                error.redact();
            }
        }
        for channel in &mut self.channels {
            channel.id = redact_text(&channel.id);
            channel.source = redact_text(&channel.source);
            channel.state = redact_text(&channel.state);
        }
        for watch in &mut self.watches {
            watch.id = redact_text(&watch.id);
            watch.channel = redact_text(&watch.channel);
            watch.source = redact_text(&watch.source);
            watch.state = redact_text(&watch.state);
        }
        for error in &mut self.recent_errors {
            error.redact();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeBuild {
    pub name: String,
    pub version: String,
    pub target: String,
    pub profile: String,
    #[serde(default)]
    pub git_commit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeCloud {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<String>,
    #[serde(default)]
    pub reconnects: u64,
    #[serde(default)]
    pub last_ready_unix_ms: Option<i64>,
    #[serde(default)]
    pub last_error: Option<RuntimeError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeSource {
    pub product: String,
    #[serde(rename = "name")]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub conflict: bool,
    #[serde(default)]
    pub sessions: u64,
    #[serde(default)]
    pub clients: u64,
    #[serde(default)]
    pub last_seen_unix_ms: i64,
    pub state: String,
    #[serde(default)]
    pub channels: usize,
    #[serde(default)]
    pub watches: usize,
    #[serde(default)]
    pub last_attached_unix_ms: Option<i64>,
    #[serde(default)]
    pub last_error: Option<RuntimeError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeChannel {
    pub id: String,
    pub source: String,
    pub state: String,
    #[serde(default)]
    pub watches: usize,
    #[serde(default)]
    pub opened_unix_ms: i64,
    #[serde(default)]
    pub last_activity_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeWatch {
    pub id: String,
    pub channel: String,
    pub source: String,
    pub state: String,
    #[serde(default)]
    pub replacements: u64,
    #[serde(default)]
    pub started_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuntimeError {
    pub code: String,
    pub layer: String,
    pub trace_id: String,
    pub message: String,
    #[serde(default)]
    pub at_unix_ms: i64,
}

impl RuntimeError {
    fn redact(&mut self) {
        use crate::diagnostics::redact::redact_text;
        self.code = redact_text(&self.code);
        self.layer = redact_text(&self.layer);
        self.trace_id = redact_text(&self.trace_id);
        self.message = redact_text(&self.message);
    }
}

/// Redacted diagnostic snapshot shown by `whalerein doctor`.
///
/// Local disk facts (the paired Access address and unfinished command counts)
/// are always present. `runtime` is the Host's canonical runtime view, filled
/// only when doctor actually queried the Host; an unfilled value means the
/// capture was taken without a Host query and must be rendered as unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema: String,
    pub address: Option<String>,
    pub commands: CommandDiagnostics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeSnapshot>,
}

/// Local-only association between one report label and a profile-scoped Host.
///
/// `host_ref` is decoration metadata used by an authorized client to resolve a
/// directory name and OS family for display. It is never serialized into the
/// captured `bytes`, `text` or `summary` and must not be logged, exported or
/// shared. The report itself keeps only the anonymous `label`.
#[derive(Clone, PartialEq, Eq)]
pub struct DiagnosticsHost {
    /// Anonymous ordinal label, matching the report's `hosts` order.
    pub label: String,
    /// Local profile-scoped Host identity. Never leaves the client process in
    /// a diagnostic document.
    pub host_ref: String,
    /// In-process connection state captured for this row.
    pub connection_state: String,
}

impl std::fmt::Debug for DiagnosticsHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DiagnosticsHost")
            .field("label", &self.label)
            .field("host_ref", &"<local-only>")
            .field("connection_state", &self.connection_state)
            .finish()
    }
}

/// One immutable redacted diagnostic capture.
///
/// Core builds the document once from allowlisted facts. The preview text, a
/// saved file and a platform share action all consume the same UTF-8 `bytes`;
/// `text` is that exact document decoded, never a separately rendered
/// projection. Only an explicit refresh replaces the capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsSnapshot {
    /// Version of the captured document.
    pub schema: String,
    /// Safe opaque correlation ID for this capture.
    pub capture_id: String,
    /// Unix milliseconds at which the capture was taken.
    pub capture_time_unix_ms: i64,
    /// Exact UTF-8 report bytes shared by preview, save and share.
    pub bytes: Vec<u8>,
    /// The full report view, decoded from `bytes` without rewriting them.
    pub text: String,
    /// Bounded human summary rendered from `bytes`.
    pub summary: String,
    /// Fields the captured report promises to redact.
    pub redaction_fields: Vec<String>,
    /// Stable code of the most recent retained local failure, when available.
    pub last_failure_code: Option<String>,
    /// Local-only label-to-Host mapping. Excluded from the captured document
    /// and from any serialization of this type so it cannot leak into a share.
    #[serde(default, skip)]
    pub hosts: Vec<DiagnosticsHost>,
}

impl DiagnosticsSnapshot {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn full_text(&self) -> &str {
        &self.text
    }
}

/// State of a diagnostic export destination at inspection time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticExportTarget {
    /// Nothing exists at the path; exclusive creation is safe.
    New,
    /// A regular file exists; replacement requires affirmative consent.
    ExistingRegularFile,
}

/// How a captured snapshot may be written to a destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticExportMode {
    /// Exclusive, no-clobber creation. A concurrent file survives.
    CreateNew,
    /// Staged replacement of an explicitly authorized regular file.
    ReplaceExisting,
}

/// Manifest returned before/after a diagnostic export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportManifest {
    pub schema: String,
    pub path: String,
    pub fields: Vec<String>,
    pub redactions: Vec<String>,
    pub bytes: u64,
    /// Correlation ID of the capture whose bytes were written.
    #[serde(default)]
    pub capture_id: String,
    /// Capture time of the bytes that were written.
    #[serde(default)]
    pub capture_time_unix_ms: i64,
}

impl ExportManifest {
    pub fn fields() -> Vec<String> {
        vec![
            "schema".into(),
            "core_version".into(),
            "protocol_version".into(),
            "capture_id".into(),
            "captured_at_unix_ms".into(),
            "report.address".into(),
            "report.commands.non_terminal".into(),
            "report.commands.unknown".into(),
            "report.runtime.schema_version".into(),
            "report.runtime.generated_at_unix_ms".into(),
            "report.runtime.connected_clients".into(),
            "report.runtime.started_at_unix_ms".into(),
            "report.runtime.build.name".into(),
            "report.runtime.build.version".into(),
            "report.runtime.build.target".into(),
            "report.runtime.build.profile".into(),
            "report.runtime.build.git_commit".into(),
            "report.runtime.cloud.state".into(),
            "report.runtime.cloud.reconnects".into(),
            "report.runtime.cloud.last_ready_unix_ms".into(),
            "report.runtime.cloud.last_error".into(),
            "report.runtime.sources".into(),
            "report.runtime.channels".into(),
            "report.runtime.watches".into(),
            "report.runtime.recent_errors".into(),
            "cache_warning".into(),
            "hosts.label".into(),
            "hosts.connection_state".into(),
            "metrics".into(),
            "last_failure.code".into(),
            "last_failure.trace_id".into(),
            "last_failure.recorded_at_unix_ms".into(),
            "last_failure.events".into(),
        ]
    }

    pub fn redactions() -> Vec<String> {
        vec![
            "message content".into(),
            "tool arguments".into(),
            "draft text".into(),
            "private keys".into(),
            "device tokens".into(),
            "pairing tokens".into(),
            "full ciphertext".into(),
            "host and device ids".into(),
            "workspace, authority, and Agent identities".into(),
            "directory names and local host identities".into(),
        ]
    }
}

/// Pairing prompt shown to the user before msg3 is sent.
///
/// `display_name` and `os_family` are the advisory pre-pair directory preview.
/// They are display-only: never authority, a pin, a prompt decision or stored
/// state, and they default to empty when Access cannot provide them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingPrompt {
    pub host_id: String,
    pub access_url: String,
    pub fingerprint: String,
    pub fingerprint_display: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub os_family: String,
}

/// Whether unconfirmed command identities could be durably recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevocationRetention {
    Recorded,
    Unverified,
}

/// Confirmed revocation and its command-identity retention outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationOutcome {
    pub device_id: String,
    pub retention: RevocationRetention,
}

/// Redacted evidence of a pairing requiring review or having a known outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingHistoryRecord {
    pub claim_id: String,
    pub host_id: String,
    pub fingerprint: String,
    pub status: String,
}

/// Result of a successful pairing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub host_id: String,
    pub device_id: String,
    pub fingerprint: String,
    pub access_url: String,
    /// Host-assigned opaque grant identity committed by this pairing. Absent
    /// for a legacy Host; it is never derived from a label or fingerprint and
    /// is not rendered in human output or diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_grant_id: Option<String>,
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        hex::decode(text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_prompt_defaults_absent_preview_fields() {
        let prompt: PairingPrompt = serde_json::from_str(
            r#"{"host_id":"h","access_url":"https://access.test","fingerprint":"f","fingerprint_display":"F"}"#,
        )
        .unwrap();
        assert_eq!(prompt.display_name, "");
        assert_eq!(prompt.os_family, "");
        let with_preview: PairingPrompt = serde_json::from_value(serde_json::json!({
            "host_id": "h",
            "access_url": "https://access.test",
            "fingerprint": "f",
            "fingerprint_display": "F",
            "display_name": "Studio",
            "os_family": "macos",
        }))
        .unwrap();
        assert_eq!(with_preview.display_name, "Studio");
        assert_eq!(with_preview.os_family, "macos");
    }

    #[test]
    fn online_status_names_are_stable() {
        assert_eq!(OnlineStatus::HostOffline.as_str(), "host_offline");
        assert!(OnlineStatus::Unknown.is_terminal());
        assert!(!OnlineStatus::HostAccepted.is_terminal());
        assert_eq!(
            OnlineStatus::from_proto(whalerein_proto::OnlineStatus::Succeeded as i32),
            Some(OnlineStatus::Succeeded)
        );
        assert_eq!(OnlineStatus::from_proto(0), None);
        assert_eq!(OnlineStatus::from_proto(999), None);
    }

    #[test]
    fn preserves_session_summary_fields_through_proto_conversion() {
        let summary = SessionSummary {
            instance_id: String::new(),
            session_id: "s-1".into(),
            title: "title".into(),
            cwd: "/tmp".into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: true,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: "cli".into(),
            history_cursor: "source-head".into(),
            source_capabilities: None,
            queued_prompts: 2,
            archived: true,
        };
        let proto: whalerein_proto::SessionSummary = summary.clone().into();
        assert_eq!(SessionSummary::from(proto), summary);
    }

    #[test]
    fn export_manifest_lists_fields_and_redactions() {
        let fields = ExportManifest::fields();
        assert_eq!(
            fields,
            vec![
                "schema".to_owned(),
                "core_version".to_owned(),
                "protocol_version".to_owned(),
                "capture_id".to_owned(),
                "captured_at_unix_ms".to_owned(),
                "report.address".to_owned(),
                "report.commands.non_terminal".to_owned(),
                "report.commands.unknown".to_owned(),
                "report.runtime.schema_version".to_owned(),
                "report.runtime.generated_at_unix_ms".to_owned(),
                "report.runtime.connected_clients".to_owned(),
                "report.runtime.started_at_unix_ms".to_owned(),
                "report.runtime.build.name".to_owned(),
                "report.runtime.build.version".to_owned(),
                "report.runtime.build.target".to_owned(),
                "report.runtime.build.profile".to_owned(),
                "report.runtime.build.git_commit".to_owned(),
                "report.runtime.cloud.state".to_owned(),
                "report.runtime.cloud.reconnects".to_owned(),
                "report.runtime.cloud.last_ready_unix_ms".to_owned(),
                "report.runtime.cloud.last_error".to_owned(),
                "report.runtime.sources".to_owned(),
                "report.runtime.channels".to_owned(),
                "report.runtime.watches".to_owned(),
                "report.runtime.recent_errors".to_owned(),
                "cache_warning".to_owned(),
                "hosts.label".to_owned(),
                "hosts.connection_state".to_owned(),
                "metrics".to_owned(),
                "last_failure.code".to_owned(),
                "last_failure.trace_id".to_owned(),
                "last_failure.recorded_at_unix_ms".to_owned(),
                "last_failure.events".to_owned(),
            ]
        );
        let redactions = ExportManifest::redactions();
        assert!(redactions.contains(&"private keys".into()));
        assert!(redactions.contains(&"full ciphertext".into()));
        assert!(redactions.contains(&"directory names and local host identities".into()));
    }

    #[test]
    fn runtime_snapshot_redacts_build_fields_and_host_free_form_text() {
        let mqtt_user = "broker-user-9c1";
        let mqtt_secret = "broker-secret-7f3";
        let access_token = "access-token-4d2";
        let proxy_secret = "dXNlcjpwYXNz";
        let commit_secret = "commit-secret-8a4";
        let source_secret = "source-secret-1b6";
        let cloud_secret = "cloud-secret-5e0";
        let channel_secret = "channel-secret-2c9";
        let watch_secret = "watch-secret-6d7";
        let document = serde_json::json!({
            "schema_version": 2,
            "generated_at_unix_ms": 1,
            "started_at_unix_ms": 0,
            "build": {
                "name": format!("whalerein-hub accessToken={access_token}"),
                "version": "0.1.0",
                "target": format!("mqtt://{mqtt_user}:{mqtt_secret}@broker.example:8883"),
                "profile": format!("debug Proxy-Authorization: Basic {proxy_secret}"),
                "git_commit": format!("clientSecret={commit_secret}")
            },
            "cloud": {
                "state": format!("ready password={cloud_secret}"),
                "authority": "cloud:workspace:region",
                "reconnects": 0
            },
            "sources": [{
                "product": "codex",
                "name": "Work",
                "state": format!("failed password={source_secret}")
            }],
            "channels": [{
                "id": "channel-1",
                "source": "host",
                "state": format!("open token={channel_secret}")
            }],
            "watches": [{
                "id": "watch-1",
                "channel": "channel-1",
                "source": "host",
                "state": format!("active password={watch_secret}")
            }],
            "recent_errors": [{
                "code": "adapter_attach_failed",
                "layer": "adapter",
                "trace_id": "0123456789abcdef",
                "message": "attach failed"
            }]
        });

        let snapshot = RuntimeSnapshot::from_wire_json(&document.to_string()).unwrap();
        for secret in [
            mqtt_user,
            mqtt_secret,
            access_token,
            commit_secret,
            source_secret,
            cloud_secret,
            channel_secret,
            watch_secret,
        ] {
            assert!(
                !serde_json::to_string(&snapshot).unwrap().contains(secret),
                "{secret} leaked from the snapshot"
            );
        }
        assert_eq!(
            snapshot.build.target,
            "mqtt://[REDACTED]@broker.example:8883"
        );
        assert!(snapshot.build.name.contains("[REDACTED]"));
        assert!(snapshot.build.profile.contains("[REDACTED]"));
        assert!(!serde_json::to_string(&snapshot)
            .unwrap()
            .contains(proxy_secret));
        assert_eq!(snapshot.sources[0].product, "codex");
        assert_eq!(snapshot.channels[0].id, "channel-1");
        assert_eq!(snapshot.watches[0].id, "watch-1");
        assert_eq!(snapshot.recent_errors[0].code, "adapter_attach_failed");

        let reencoded = serde_json::to_string(&snapshot).unwrap();
        let again = RuntimeSnapshot::from_wire_json(&reencoded).unwrap();
        assert_eq!(again, snapshot, "snapshot redaction is not idempotent");
    }

    #[test]
    fn runtime_snapshot_rejects_unsupported_schema_versions() {
        let mut document: serde_json::Value =
            serde_json::from_str(&crate::api::test_support::default_runtime_snapshot_json())
                .unwrap();
        document["schema_version"] = serde_json::json!(RUNTIME_SNAPSHOT_SCHEMA_VERSION);
        assert!(RuntimeSnapshot::from_wire_json(&document.to_string()).is_ok());

        for version in [1_u64, 999] {
            document["schema_version"] = serde_json::json!(version);
            let error = RuntimeSnapshot::from_wire_json(&document.to_string())
                .expect_err("an unsupported schema version was accepted");
            assert!(
                error
                    .to_string()
                    .contains("unsupported runtime snapshot schema version"),
                "{error}"
            );
        }
    }

    #[test]
    fn converts_proto_host_info_to_public_host_info() {
        let host: HostInfo = whalerein_proto::HostInfo {
            host_id: "h".into(),
            online: true,
            protocol_version: 1,
            fingerprint: "f".into(),
            ..Default::default()
        }
        .into();
        assert_eq!(host.host_id, "h");
    }

    #[test]
    fn unknown_enums_never_project_as_the_zero_value() {
        let approval: ApprovalInfo = whalerein_proto::Approval {
            state: 99,
            decision: 98,
            ..Default::default()
        }
        .into();
        assert_eq!(approval.state, "UNKNOWN_ENUM_99");
        assert_eq!(approval.decision, "UNKNOWN_ENUM_98");

        let unspecified: ApprovalInfo = whalerein_proto::Approval::default().into();
        assert_eq!(unspecified.state, "APPROVAL_STATE_UNSPECIFIED");
        assert_eq!(unspecified.decision, "APPROVAL_DECISION_UNSPECIFIED");

        let batch: QuestionBatchInfo = whalerein_proto::QuestionBatch {
            phase: 99,
            ..Default::default()
        }
        .into();
        assert_eq!(batch.phase, "UNKNOWN_ENUM_99");

        let queue: PendingQueue = whalerein_proto::PendingQueue {
            items: vec![whalerein_proto::PendingQueueItem {
                placement: 97,
                ..Default::default()
            }],
            ..Default::default()
        }
        .into();
        assert_eq!(queue.items[0].placement, "UNKNOWN_ENUM_97");

        let catalog: ModelCatalog = whalerein_proto::ModelCatalog {
            failures: vec![whalerein_proto::ModelProviderFailure {
                id: "p".into(),
                name: "p".into(),
                code: 96,
            }],
            ..Default::default()
        }
        .into();
        assert_eq!(catalog.failures[0].code, "UNKNOWN_ENUM_96");
    }

    fn reviewed_approval(
        availability: whalerein_proto::ApprovalReviewAvailability,
    ) -> ApprovalInfo {
        whalerein_proto::Approval {
            instance_id: String::new(),
            approval_id: "approval-1".into(),
            session_id: "session-1".into(),
            tool_name: "bash".into(),
            call_id: "call-1".into(),
            reason: "fixture".into(),
            digest: vec![0xab; 32],
            version: 3,
            expires_at_unix_ms: 9,
            state: whalerein_proto::ApprovalState::Pending as i32,
            decision: whalerein_proto::ApprovalDecision::Unspecified as i32,
            review_action: "Change [REDACTED] credential scope".into(),
            review_target: "Sources/[REDACTED].swift".into(),
            review_impact: "Replaces the selected file content.".into(),
            review_availability: availability as i32,
        }
        .into()
    }

    #[test]
    fn approval_review_projects_masked_facts_and_fails_closed() {
        use whalerein_proto::ApprovalReviewAvailability as Availability;

        let complete = reviewed_approval(Availability::ApprovalReviewComplete);
        assert_eq!(complete.review_action, "Change [REDACTED] credential scope");
        assert_eq!(complete.review_target, "Sources/[REDACTED].swift");
        assert_eq!(
            complete.review_impact,
            "Replaces the selected file content."
        );
        assert_eq!(complete.review_availability, "complete");

        assert_eq!(
            reviewed_approval(Availability::ApprovalReviewIncomplete).review_availability,
            "incomplete"
        );
        assert_eq!(
            reviewed_approval(Availability::ApprovalReviewUnavailable).review_availability,
            "unavailable"
        );
        // Unspecified and unknown values never claim completeness.
        assert_eq!(
            reviewed_approval(Availability::ApprovalReviewUnspecified).review_availability,
            "unavailable"
        );
        let unknown: ApprovalInfo = whalerein_proto::Approval {
            review_availability: 99,
            review_action: "Change [REDACTED] credential scope".into(),
            ..Default::default()
        }
        .into();
        assert_eq!(unknown.review_availability, "unavailable");
        assert_eq!(unknown.review_action, "Change [REDACTED] credential scope");

        // The default projection preserves empty facts instead of inventing
        // them from the tool name or reason.
        let absent: ApprovalInfo = whalerein_proto::Approval::default().into();
        assert!(absent.review_action.is_empty());
        assert!(absent.review_target.is_empty());
        assert!(absent.review_impact.is_empty());
        assert_eq!(absent.review_availability, "unavailable");
    }

    #[test]
    fn approval_review_serde_defaults_keep_older_records_readable() {
        // An ApprovalInfo serialized before the review fields existed still
        // decodes, and a missing availability fails closed as `unavailable`.
        let old = r#"{
            "approval_id":"a",
            "session_id":"s",
            "tool_name":"bash",
            "call_id":"c",
            "reason":"why",
            "digest":"abab",
            "version":3,
            "expires_at_unix_ms":9,
            "state":"APPROVAL_STATE_PENDING",
            "decision":"APPROVAL_DECISION_UNSPECIFIED"
        }"#;
        let info: ApprovalInfo = serde_json::from_str(old).unwrap();
        assert!(info.review_action.is_empty());
        assert!(info.review_target.is_empty());
        assert!(info.review_impact.is_empty());
        assert_eq!(info.review_availability, "unavailable");

        let complete =
            reviewed_approval(whalerein_proto::ApprovalReviewAvailability::ApprovalReviewComplete);
        let value = serde_json::to_value(&complete).unwrap();
        assert_eq!(value["review_action"], "Change [REDACTED] credential scope");
        assert_eq!(value["review_target"], "Sources/[REDACTED].swift");
        assert_eq!(
            value["review_impact"],
            "Replaces the selected file content."
        );
        assert_eq!(value["review_availability"], "complete");
    }

    #[test]
    fn capability_projection_keeps_every_flag_and_never_invents_a_delivery_mode() {
        let capabilities: SessionCapabilities = whalerein_proto::SourceCapabilities {
            history: true,
            resumable_history: true,
            live_text: true,
            interrupt: true,
            approvals: true,
            delivery_modes: vec![whalerein_proto::DeliveryMode::StartIfIdle as i32, 99],
            model_selection: true,
            pending_queue_read: true,
            pending_queue_edit: false,
            pending_queue_remove: false,
            pending_queue_steer: true,
            questions_read: true,
            questions_answer_open: false,
            questions_answer_continued: true,
            session_fork: true,
            ..Default::default()
        }
        .into();
        assert!(capabilities.history);
        assert!(capabilities.model_selection);
        assert!(capabilities.pending_queue_read);
        assert!(!capabilities.pending_queue_edit);
        assert!(capabilities.pending_queue_steer);
        assert!(capabilities.questions_read);
        assert!(!capabilities.questions_answer_open);
        assert!(capabilities.questions_answer_continued);
        assert!(capabilities.session_fork);
        // An unknown delivery mode is not advertised as a supported mode.
        assert_eq!(capabilities.delivery_modes, vec!["START_IF_IDLE"]);
        let back: whalerein_proto::SourceCapabilities = capabilities.into();
        assert_eq!(back.delivery_modes.len(), 1);
        assert!(!back.pending_queue_edit);
    }

    #[test]
    fn shared_identifier_and_clock_contract_is_enforced_before_a_call() {
        use whalerein_proto::{validate_id, IdKind};
        assert!(validate_id(IdKind::Request, "req-1").is_ok());
        assert!(validate_id(IdKind::Request, "req|1").is_err());
        assert!(validate_id(IdKind::Session, "session/ü").is_ok());
        assert!(validate_id(IdKind::Command, "").is_ok());
        assert!(validate_id(IdKind::Request, "").is_err());
        assert!(validate_id(IdKind::Request, &"a".repeat(129)).is_err());

        let now = 1_000_000;
        assert!(whalerein_proto::validate_pairing_signature_time(now - 120_000, now).is_ok());
        assert!(whalerein_proto::validate_pairing_signature_time(now - 120_001, now).is_err());
        assert!(!whalerein_proto::is_expired(now + 1, now));
        assert!(whalerein_proto::is_expired(now, now));
    }

    #[test]
    fn converts_proto_session_list_with_source_and_completeness() {
        let list = SessionList::from_proto(
            whalerein_proto::SessionList {
                next_cursor: None,
                sessions: vec![whalerein_proto::SessionSummary {
                    session_id: "s".into(),
                    ..Default::default()
                }],
            },
            "dsh",
            true,
        );
        assert_eq!(list.sessions.len(), 1);
        assert_eq!(list.source, "dsh");
        assert!(list.complete);
    }
}

/// Durable routing and identity for a command that may need result recovery.
/// Contains no message content, tool arguments, credentials, or channel keys.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingCommand {
    pub access_url: String,
    pub host_fingerprint: String,
    pub request_id: String,
    pub command_id: String,
    pub host_id: String,
    pub device_id: String,
    pub status: OnlineStatus,
}

/// State-only observation returned by a native-backed session wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitObservation {
    pub session_id: String,
    pub reason: WaitReason,
    pub state: WaitState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Idle,
    InputRequired,
    Timeout,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitState {
    pub active: bool,
    pub running: bool,
    pub queue_available: bool,
    pub pending_input: Vec<WaitInput>,
}

/// Evidenced pending-input kinds shared by wait and send follow-up. They are
/// informational and never answer an approval or question.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Approval,
    Question,
    Other,
}

/// Existing wait vocabulary; kept as an alias of [`InputKind`].
pub type WaitInput = InputKind;

/// An online observation; queue contents are not cached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingQueue {
    pub session_id: String,
    pub available: bool,
    pub running: bool,
    pub items: Vec<PendingQueueItem>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PendingQueueItem {
    pub item_id: String,
    pub placement: String,
    pub delivery_id: Option<String>,
    pub blocks: Vec<PendingQueueBlock>,
    pub actions: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PendingQueueBlock {
    Text {
        text: String,
    },
    Attachment {
        media_type: String,
        name: String,
        size: u64,
        available: bool,
    },
    Unavailable,
}
impl From<whalerein_proto::PendingQueue> for PendingQueue {
    fn from(value: whalerein_proto::PendingQueue) -> Self {
        use whalerein_proto::content_block::Content;
        Self {
            session_id: value.session_id,
            available: value.available,
            running: value.running,
            items: value
                .items
                .into_iter()
                .map(|item| PendingQueueItem {
                    item_id: item.item_id,
                    placement: enum_label::<whalerein_proto::QueuePlacement>(
                        item.placement,
                        |placement| placement.as_str_name(),
                    ),
                    delivery_id: if item.delivery_id.is_empty() {
                        None
                    } else {
                        Some(item.delivery_id)
                    },
                    blocks: item
                        .blocks
                        .into_iter()
                        .map(|block| match block.content {
                            Some(Content::Text(text)) => {
                                PendingQueueBlock::Text { text: text.text }
                            }
                            Some(Content::Attachment(attachment)) => {
                                PendingQueueBlock::Attachment {
                                    media_type: attachment.media_type,
                                    name: attachment.name,
                                    size: attachment.size,
                                    available: attachment.available,
                                }
                            }
                            _ => PendingQueueBlock::Unavailable,
                        })
                        .collect(),
                    actions: item
                        .actions
                        .into_iter()
                        .filter_map(|action| whalerein_proto::QueueAction::try_from(action).ok())
                        .map(|action| action.as_str_name().to_owned())
                        .collect(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingQueueAction {
    Edit,
    Remove,
    Promote,
}
impl From<PendingQueueAction> for whalerein_proto::QueueAction {
    fn from(value: PendingQueueAction) -> Self {
        match value {
            PendingQueueAction::Edit => Self::Edit,
            PendingQueueAction::Remove => Self::Remove,
            PendingQueueAction::Promote => Self::Promote,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOptionInfo {
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionSubjectInfo {
    pub name: String,
    pub icon: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionDisplayInfo {
    pub question: Option<std::collections::HashMap<String, String>>,
    pub detail: Option<std::collections::HashMap<String, String>>,
    pub approve: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionIntentInfo {
    pub kind: String,
    pub approve: String,
    pub reject: Option<String>,
    pub always: Option<String>,
    pub call_id: Option<String>,
    pub subject: Option<QuestionSubjectInfo>,
    pub display: Option<QuestionDisplayInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionItemInfo {
    pub id: String,
    pub question: String,
    pub detail: Option<String>,
    pub header: Option<String>,
    pub options: Vec<QuestionOptionInfo>,
    pub multi_select: bool,
    pub intent: Option<QuestionIntentInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub id: String,
    pub selected: Vec<String>,
    pub custom: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionBatchInfo {
    pub session_id: String,
    pub batch_id: String,
    pub source_epoch: String,
    pub version: u64,
    #[serde(with = "hex_bytes")]
    pub digest: Vec<u8>,
    pub phase: String,
    pub questions: Vec<QuestionItemInfo>,
    pub answerable: bool,
    pub content_unavailable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionPageInfo {
    pub batches: Vec<QuestionBatchInfo>,
    pub next_cursor: String,
    /// Stamp of the complete inventory this page was derived from. Present on
    /// the new contract; a missing stamp never establishes a current view.
    pub stamp: Option<QuestionStamp>,
    /// True only on the final page of the same stamped inventory.
    pub complete: bool,
    /// Encoded wire size of this page (including its stamp, cursor and batches
    /// but excluding the outer HostResult envelope). Core charges the complete
    /// staged collection against the existing logical-envelope budget.
    pub encoded_bytes: usize,
}

/// Which facets one session observation should deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationInterests {
    pub conversation: bool,
    pub questions: bool,
    #[serde(default)]
    pub(crate) recent_page: Option<(u32, u32)>,
}

impl ObservationInterests {
    pub fn conversation() -> Self {
        Self {
            conversation: true,
            recent_page: None,
            questions: false,
        }
    }

    pub fn questions() -> Self {
        Self {
            conversation: false,
            recent_page: None,
            questions: true,
        }
    }

    pub fn both() -> Self {
        Self {
            conversation: true,
            recent_page: None,
            questions: true,
        }
    }

    /// Establish a bounded recent history position while attaching the live observer.
    pub fn with_recent_history(mut self, max_messages: u32, max_bytes: u32) -> Self {
        self.recent_page = Some((max_messages, max_bytes));
        self
    }

    /// Observe a bounded recent conversation and Questions.
    pub fn paged_conversation(max_messages: u32, max_bytes: u32) -> Self {
        Self::both().with_recent_history(max_messages, max_bytes)
    }

    pub fn is_empty(&self) -> bool {
        !self.conversation && !self.questions
    }
}

impl From<ObservationInterests> for whalerein_proto::ObservationInterests {
    fn from(value: ObservationInterests) -> Self {
        Self {
            conversation: value.conversation,
            questions: value.questions,
        }
    }
}

/// Source observation epoch plus monotonic normalized-inventory revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionStamp {
    pub observation_epoch: String,
    pub revision: u64,
}

impl From<whalerein_proto::QuestionStamp> for QuestionStamp {
    fn from(value: whalerein_proto::QuestionStamp) -> Self {
        Self {
            observation_epoch: value.observation_epoch,
            revision: value.revision,
        }
    }
}

impl From<QuestionStamp> for whalerein_proto::QuestionStamp {
    fn from(value: QuestionStamp) -> Self {
        Self {
            observation_epoch: value.observation_epoch,
            revision: value.revision,
        }
    }
}

/// Readiness of the question facet. Only `Current` can establish an empty
/// pending collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionFreshness {
    Loading,
    Current,
    Stale,
    Unavailable,
    Unsupported,
}

/// Core-owned question facet state delivered by one observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionView {
    pub freshness: QuestionFreshness,
    pub stamp: Option<QuestionStamp>,
    pub batches: Vec<QuestionBatchInfo>,
    /// Stable failure code, never question content.
    pub error: Option<String>,
}

impl QuestionView {
    pub fn loading() -> Self {
        Self {
            freshness: QuestionFreshness::Loading,
            stamp: None,
            batches: Vec::new(),
            error: None,
        }
    }

    pub fn current(stamp: QuestionStamp, batches: Vec<QuestionBatchInfo>) -> Self {
        Self {
            freshness: QuestionFreshness::Current,
            stamp: Some(stamp),
            batches,
            error: None,
        }
    }

    pub fn stale(
        stamp: Option<QuestionStamp>,
        batches: Vec<QuestionBatchInfo>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            freshness: QuestionFreshness::Stale,
            stamp,
            batches,
            error: Some(error.into()),
        }
    }

    pub fn unavailable(
        stamp: Option<QuestionStamp>,
        batches: Vec<QuestionBatchInfo>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            freshness: QuestionFreshness::Unavailable,
            stamp,
            batches,
            error: Some(error.into()),
        }
    }

    pub fn unsupported(error: impl Into<String>) -> Self {
        Self {
            freshness: QuestionFreshness::Unsupported,
            stamp: None,
            batches: Vec::new(),
            error: Some(error.into()),
        }
    }
}

/// One producer-scoped observation event.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEvent {
    pub session: crate::session::SessionKey,
    pub observation_id: String,
    pub generation: u64,
    /// Core delivery ordinal for a conversation update that names one
    /// (`preview`, `message`, `attempt_ended`). Internal metadata only; it is
    /// never serialized into user-visible output.
    pub delivery: Option<u64>,
    /// Tokenized stream/block/sequence range for a delivered preview. Present
    /// only when a live frame names an increment; internal metadata like
    /// `delivery`, never serialized into user-visible output.
    pub preview_range: Option<crate::observation::bench::FrameRange>,
    pub payload: SessionEventPayload,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEventPayload {
    Conversation(crate::conversation::ViewUpdate),
    Questions(QuestionView),
    HistorySnapshot(HistorySnapshot),
    HistoryUnavailable { code: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySnapshot {
    pub page: crate::history::HistoryPage,
    pub continuity: HistoryContinuity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryContinuity {
    /// Core verified continuity from the previous range in this observation.
    Continuous,
    /// Install this window atomically. Includes the first delivered range.
    Replacement,
}

impl From<whalerein_proto::QuestionBatch> for QuestionBatchInfo {
    fn from(value: whalerein_proto::QuestionBatch) -> Self {
        Self {
            session_id: value.session_id,
            batch_id: value.batch_id,
            source_epoch: value.source_epoch,
            version: value.version,
            digest: value.digest,
            phase: enum_label::<whalerein_proto::QuestionPhase>(value.phase, |phase| {
                phase.as_str_name()
            }),
            questions: value
                .questions
                .into_iter()
                .map(|item| QuestionItemInfo {
                    id: item.id,
                    question: item.question,
                    detail: item.detail,
                    header: item.header,
                    options: item
                        .options
                        .into_iter()
                        .map(|option| QuestionOptionInfo {
                            label: option.label,
                            description: option.description,
                        })
                        .collect(),
                    multi_select: item.multi_select,
                    intent: item.intent.map(|intent| QuestionIntentInfo {
                        kind: intent.kind,
                        approve: intent.approve,
                        reject: intent.reject,
                        always: intent.always,
                        call_id: intent.call_id,
                        subject: intent.subject.map(|subject| QuestionSubjectInfo {
                            name: subject.name,
                            icon: subject.icon,
                        }),
                        display: intent.display.map(|display| QuestionDisplayInfo {
                            question: display.question.map(|value| value.translations),
                            detail: display.detail.map(|value| value.translations),
                            approve: display.approve.map(|value| value.translations),
                        }),
                    }),
                })
                .collect(),
            answerable: value.answerable,
            content_unavailable: value.content_unavailable,
        }
    }
}

impl QuestionBatchInfo {
    /// Typed phase for client validation. An unknown wire label stays `None`
    /// so a newer Host cannot be silently treated as answerable.
    pub fn phase_value(&self) -> Option<QuestionPhase> {
        QuestionPhase::parse(&self.phase)
    }
}

/// Shared cancellation flag for one observation or command task.
///
/// The flag is cloneable and visible to every task the caller started; the
/// internal notification wakes an idle observation so cancellation does not
/// wait for the next refresh tick.
#[derive(Debug, Clone, Default)]
pub struct Cancellation(std::sync::Arc<CancellationState>);

#[derive(Debug, Default)]
struct CancellationState {
    cancelled: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl Cancellation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0
            .cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.0.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.0.notify.notified();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[cfg(test)]
mod type_projection_tests {
    use super::*;

    #[test]
    fn delivery_and_question_labels_round_trip() {
        for (mode, label) in [
            (DeliveryMode::StartIfIdle, "START_IF_IDLE"),
            (DeliveryMode::EnqueueAfterRun, "ENQUEUE_AFTER_RUN"),
            (DeliveryMode::Steer, "STEER"),
        ] {
            assert_eq!(mode.as_str_name(), label);
        }
        for (phase, label) in [
            (QuestionPhase::Open, "QUESTION_OPEN"),
            (QuestionPhase::Continued, "QUESTION_CONTINUED"),
            (QuestionPhase::Settled, "QUESTION_SETTLED"),
            (QuestionPhase::ReplyQueued, "QUESTION_REPLY_QUEUED"),
        ] {
            assert_eq!(QuestionPhase::parse(label), Some(phase));
            assert_eq!(phase.as_str(), label);
        }
        assert_eq!(QuestionPhase::parse("QUESTION_UNKNOWN"), None);
        assert_eq!(QuestionPhase::Open.receipt_phase(), "QUESTION_SETTLED");
        for phase in [
            QuestionPhase::Continued,
            QuestionPhase::Settled,
            QuestionPhase::ReplyQueued,
        ] {
            assert_eq!(phase.receipt_phase(), "QUESTION_REPLY_QUEUED");
        }
    }

    #[test]
    fn host_capabilities_and_source_availability_project_wire_values() {
        let capabilities = HostCapabilities::from(whalerein_proto::HostCapabilities {
            model_catalog: true,
            model_read: false,
            ..Default::default()
        });
        assert!(capabilities.model_catalog);
        assert!(!capabilities.model_read);

        for (availability, label) in [
            (SourceAvailability::Unspecified, "unspecified"),
            (SourceAvailability::Online, "online"),
            (SourceAvailability::Offline, "offline"),
            (SourceAvailability::Stale, "stale"),
        ] {
            assert_eq!(availability.as_str(), label);
        }
        assert_eq!(
            SourceAvailability::from(whalerein_proto::SourceAvailability::SourceStale),
            SourceAvailability::Stale
        );
        assert_eq!(
            SourceAvailability::from(whalerein_proto::SourceAvailability::Unspecified),
            SourceAvailability::Unspecified
        );
    }

    fn source(agent_id: &str, name: &str) -> SourceInstance {
        SourceInstance {
            agent_id: agent_id.into(),
            name: name.into(),
            product: "dsh".into(),
            profile: String::new(),
            status: "ready".into(),
            conflict: false,
            sessions: 0,
            clients: 0,
            last_seen_unix_ms: 0,
            current_instance_id: None,
            availability: SourceAvailability::Online,
            capabilities: SessionCapabilities::default(),
            checked: true,
            store_scope: String::new(),
        }
    }

    #[test]
    fn source_resolution_reports_absent_and_ambiguous_agents() {
        let catalog = SourceCatalog {
            instances: vec![source("agent-1", "same"), source("agent-2", "same")],
            ..Default::default()
        };
        assert_eq!(
            catalog.resolve_agent("agent-1").unwrap().agent_id,
            "agent-1"
        );
        let ambiguous = catalog.resolve_agent("same").unwrap_err();
        assert_eq!(ambiguous.code(), "selection_required");
        assert!(
            matches!(&ambiguous, crate::CoreError::SelectionRequired { candidates }
                if candidates == "agent-1, agent-2"),
            "{ambiguous:?}"
        );
        let many = SourceCatalog {
            instances: (1..=5)
                .map(|index| source(&format!("agent-{index}"), "same"))
                .collect(),
            ..Default::default()
        }
        .resolve_agent("same")
        .unwrap_err();
        assert!(
            matches!(&many, crate::CoreError::SelectionRequired { candidates }
                if candidates == "agent-1, agent-2, agent-3, agent-4"),
            "{many:?}"
        );
        let unique = SourceCatalog {
            instances: vec![source("agent-1", "unique")],
            ..Default::default()
        };
        assert_eq!(unique.resolve_agent("unique").unwrap().agent_id, "agent-1");
        assert!(matches!(
            catalog.resolve_agent("missing"),
            Err(crate::CoreError::NotFound(_))
        ));
    }

    #[test]
    fn model_catalog_projects_groups_efforts_and_failures() {
        let catalog = ModelCatalog::from(whalerein_proto::ModelCatalog {
            default_selection: Some(whalerein_proto::ModelChoice {
                provider: "provider".into(),
                model: "default".into(),
                effort: Some("low".into()),
            }),
            groups: vec![whalerein_proto::ModelProvider {
                id: "provider".into(),
                name: "Provider".into(),
                models: vec![whalerein_proto::ModelEntry {
                    id: "model".into(),
                    name: "Model".into(),
                    efforts: vec![whalerein_proto::ModelEffort {
                        id: "low".into(),
                        name: "Low".into(),
                    }],
                    default_effort: "low".into(),
                }],
            }],
            failures: vec![whalerein_proto::ModelProviderFailure {
                id: "broken".into(),
                name: "Broken".into(),
                code: whalerein_proto::ErrorCode::Unavailable as i32,
            }],
            effect_scope: "session".into(),
            complete: true,
        });
        assert_eq!(
            catalog
                .default_selection
                .as_ref()
                .map(|choice| choice.model.as_str()),
            Some("default")
        );
        assert_eq!(catalog.groups[0].models[0].efforts[0].id, "low");
        assert_eq!(catalog.groups[0].models[0].default_effort, "low");
        assert_eq!(catalog.failures[0].code, "unavailable");
        assert_eq!(catalog.effect_scope, "session");
        assert!(catalog.complete);

        let implicit = ModelChoice {
            provider: "provider".into(),
            model: "model".into(),
            effort: None,
        };
        assert_eq!(catalog.effective_effort(&implicit), Some("low"));
        let explicit = ModelChoice {
            provider: "provider".into(),
            model: "model".into(),
            effort: Some("high".into()),
        };
        assert_eq!(catalog.effective_effort(&explicit), Some("high"));

        let fallback_model = SessionModel {
            pending: None,
            last_used: None,
            default_selection: Some(implicit.clone()),
            default_is_fallback: true,
            next: None,
            pending_known: false,
        };
        assert_eq!(fallback_model.effective_choice(), Some(&implicit));
    }

    #[test]
    fn pending_queue_projects_each_block_kind() {
        let queue = PendingQueue::from(whalerein_proto::PendingQueue {
            session_id: "session-1".into(),
            available: true,
            running: false,
            items: vec![whalerein_proto::PendingQueueItem {
                item_id: "item-1".into(),
                placement: whalerein_proto::QueuePlacement::Queued as i32,
                delivery_id: "delivery-1".into(),
                blocks: vec![
                    whalerein_proto::ContentBlock {
                        block_id: "text".into(),
                        content: Some(whalerein_proto::content_block::Content::Text(
                            whalerein_proto::TextContent {
                                text: "hello".into(),
                            },
                        )),
                    },
                    whalerein_proto::ContentBlock {
                        block_id: "attachment".into(),
                        content: Some(whalerein_proto::content_block::Content::Attachment(
                            whalerein_proto::AttachmentContent {
                                media_type: "image/png".into(),
                                name: "photo.png".into(),
                                size: 3,
                                available: true,
                                attachment_ref: "attachment-1".into(),
                            },
                        )),
                    },
                    whalerein_proto::ContentBlock {
                        block_id: "notice".into(),
                        content: Some(whalerein_proto::content_block::Content::Notice(
                            whalerein_proto::NoticeContent::default(),
                        )),
                    },
                ],
                actions: vec![whalerein_proto::QueueAction::Remove as i32],
            }],
        });
        assert_eq!(queue.session_id, "session-1");
        assert_eq!(queue.items[0].delivery_id.as_deref(), Some("delivery-1"));
        assert_eq!(queue.items[0].placement, "QUEUED");
        assert_eq!(queue.items[0].actions, vec!["REMOVE".to_owned()]);
        assert!(matches!(
            queue.items[0].blocks[0],
            PendingQueueBlock::Text { ref text } if text == "hello"
        ));
        assert!(matches!(
            queue.items[0].blocks[1],
            PendingQueueBlock::Attachment { size: 3, .. }
        ));
        assert!(matches!(
            queue.items[0].blocks[2],
            PendingQueueBlock::Unavailable
        ));

        for (action, wire) in [
            (PendingQueueAction::Edit, whalerein_proto::QueueAction::Edit),
            (
                PendingQueueAction::Remove,
                whalerein_proto::QueueAction::Remove,
            ),
            (
                PendingQueueAction::Promote,
                whalerein_proto::QueueAction::Promote,
            ),
        ] {
            assert_eq!(whalerein_proto::QueueAction::from(action), wire);
        }
    }

    #[test]
    fn question_batch_projects_intent_subject_and_translations() {
        let batch = QuestionBatchInfo::from(whalerein_proto::QuestionBatch {
            session_id: "session-1".into(),
            batch_id: "batch-1".into(),
            source_epoch: "epoch".into(),
            version: 2,
            digest: vec![1, 2],
            phase: whalerein_proto::QuestionPhase::QuestionOpen as i32,
            questions: vec![whalerein_proto::QuestionItem {
                id: "question-1".into(),
                question: "Proceed?".into(),
                detail: Some("detail".into()),
                header: Some("Confirm".into()),
                options: vec![whalerein_proto::QuestionOption {
                    label: "yes".into(),
                    description: Some("continue".into()),
                }],
                multi_select: false,
                intent: Some(whalerein_proto::QuestionIntent {
                    kind: "approval".into(),
                    approve: "Approve".into(),
                    reject: Some("Reject".into()),
                    always: None,
                    call_id: Some("call-1".into()),
                    subject: Some(whalerein_proto::QuestionSubject {
                        name: "bash".into(),
                        icon: Some("terminal".into()),
                    }),
                    display: Some(whalerein_proto::QuestionDisplay {
                        question: Some(whalerein_proto::QuestionLocalizedText {
                            translations: [("en".to_owned(), "Proceed?".to_owned())]
                                .into_iter()
                                .collect(),
                        }),
                        detail: None,
                        approve: None,
                    }),
                }),
            }],
            answerable: true,
            content_unavailable: false,
        });
        assert_eq!(batch.phase_value(), Some(QuestionPhase::Open));
        let intent = batch.questions[0].intent.as_ref().unwrap();
        assert_eq!(intent.kind, "approval");
        assert_eq!(intent.approve, "Approve");
        assert_eq!(intent.reject.as_deref(), Some("Reject"));
        assert_eq!(intent.always, None);
        assert_eq!(intent.call_id.as_deref(), Some("call-1"));
        assert_eq!(
            intent.subject.as_ref().map(|subject| subject.name.as_str()),
            Some("bash")
        );
        assert_eq!(
            intent
                .display
                .as_ref()
                .and_then(|display| display.question.as_ref())
                .map(|translations| translations.len()),
            Some(1)
        );
        assert_eq!(
            QuestionStamp::from(whalerein_proto::QuestionStamp {
                observation_epoch: "epoch".into(),
                revision: 7,
            })
            .revision,
            7
        );
    }
}
