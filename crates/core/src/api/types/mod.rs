//! Stable Core-facing domain types.
//!
//! These types are not HTTP DTOs. They are the projection that CLI and future
//! bindings consume, so proto changes stay inside Core.

use serde::{Deserialize, Serialize};

/// Explicit wire label for an enum projection.
///
/// A value this build does not know becomes `UNKNOWN_ENUM_<number>` instead of
/// the zero value, so a newer peer is visible instead of being rendered as a
/// valid unspecified value. This is a deliberately non-claiming presentation
/// policy for display projections; actionable readers and response
/// classification still reject unknown enum values with
/// `protocol_version_incompatible` (WIRE reader policy #2).
pub(super) fn enum_label<E>(value: i32, known_name: impl Fn(E) -> &'static str) -> String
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
    pub model_catalog: bool,
    #[serde(default)]
    pub model_read: bool,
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
    #[serde(default)]
    pub session_create: bool,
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
            model_catalog: c.model_catalog,
            model_read: c.model_read,
            pending_queue_read: c.pending_queue_read,
            pending_queue_edit: c.pending_queue_edit,
            pending_queue_remove: c.pending_queue_remove,
            pending_queue_steer: c.pending_queue_steer,
            questions_read: c.questions_read,
            questions_answer_open: c.questions_answer_open,
            questions_answer_continued: c.questions_answer_continued,
            session_fork: c.session_fork,
            session_create: c.session_create,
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
            model_catalog: c.model_catalog,
            model_read: c.model_read,
            pending_queue_read: c.pending_queue_read,
            pending_queue_edit: c.pending_queue_edit,
            pending_queue_remove: c.pending_queue_remove,
            pending_queue_steer: c.pending_queue_steer,
            questions_read: c.questions_read,
            questions_answer_open: c.questions_answer_open,
            questions_answer_continued: c.questions_answer_continued,
            session_fork: c.session_fork,
            session_create: c.session_create,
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
    /// True when an active approval or question requires user confirmation.
    #[serde(default)]
    pub needs_confirmation: bool,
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
            needs_confirmation: value.needs_confirmation,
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
            needs_confirmation: value.needs_confirmation,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionList {
    pub sessions: Vec<SessionSummary>,
    pub source: String,
    pub complete: bool,
    /// Opaque cursor for the next page, absent on the final page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Archived sessions in the query/cwd-filtered inventory, before the
    /// archive visibility filter.
    pub archived_count: u32,
    /// Workspaces in the query/cwd-filtered inventory, before the archive
    /// visibility filter.
    pub workspaces: Vec<WorkspaceSummary>,
}

/// One page request for the unified session list.
///
/// The Host owns aggregation, ordering, filtering and workspace summaries; the
/// cursor is opaque and bound to this exact filter scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionListRequest {
    pub host_id: String,
    pub instance_id: Option<String>,
    pub cursor: Option<String>,
    pub limit: u32,
    pub query: String,
    pub include_archived: bool,
    pub cwd: Option<String>,
}

impl SessionListRequest {
    /// A first page for one Host with no filters and the contract default limit.
    pub fn first_page(host_id: impl Into<String>) -> Self {
        Self {
            host_id: host_id.into(),
            instance_id: None,
            cursor: None,
            limit: 50,
            query: String::new(),
            include_archived: false,
            cwd: None,
        }
    }
}

/// Request one complete session inventory assembled from Host pages.
///
/// The Host owns aggregation, ordering, filtering and workspace summaries. Core
/// owns the client policy around them: it resolves an Agent id or display name,
/// drains every page of the opaque Host cursor, restarts a traversal whose
/// cursor the Host invalidated as `snapshot_required`, and refuses a cursor
/// cycle. Callers pass filters and render the assembled list only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInventoryRequest {
    pub host_id: String,
    /// Stable Agent id or exact unique display name, trimmed before use.
    pub agent: Option<String>,
    /// Case-insensitive title/working-directory search forwarded to the Host.
    pub query: String,
    pub include_archived: bool,
    /// Host page size. `None` selects Core's default; explicit values are
    /// clamped into the Host's supported range before any request is sent.
    pub page_limit: Option<u32>,
}

impl SessionInventoryRequest {
    /// A complete inventory for one Host with no filters or Agent selector.
    pub fn new(host_id: impl Into<String>) -> Self {
        Self {
            host_id: host_id.into(),
            agent: None,
            query: String::new(),
            include_archived: false,
            page_limit: None,
        }
    }
}

/// Case-insensitive, whitespace-separated session search.
///
/// Every term must appear in the title or the working directory (`AND`
/// semantics). An empty or whitespace-only query matches every session.
pub fn matches_session_query(title: &str, cwd: &str, query: &str) -> bool {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return true;
    }
    let title = title.to_lowercase();
    let cwd = cwd.to_lowercase();
    terms
        .iter()
        .all(|term| title.contains(term) || cwd.contains(term))
}

/// Lightweight project overview projected from the Host inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    pub cwd: String,
    pub name: String,
    pub instance_id: String,
    pub session_count: u32,
    pub active_count: u32,
    pub latest_updated_at_unix_ms: i64,
}

impl SessionList {
    pub fn from_proto(value: whalerein_proto::SessionList, source: &str, complete: bool) -> Self {
        Self {
            sessions: value.sessions.into_iter().map(Into::into).collect(),
            source: source.to_owned(),
            complete,
            next_cursor: value.next_cursor.filter(|cursor| !cursor.is_empty()),
            archived_count: value.archived_count,
            workspaces: value
                .workspaces
                .into_iter()
                .map(|workspace| WorkspaceSummary {
                    cwd: workspace.cwd,
                    name: workspace.name,
                    instance_id: workspace.instance_id,
                    session_count: workspace.session_count,
                    active_count: workspace.active_count,
                    latest_updated_at_unix_ms: workspace.latest_updated_at_unix_ms,
                })
                .collect(),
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
    /// Legacy: reachable, but its last inventory was incomplete or a fence advanced.
    Stale,
    /// Enabled, but needs attention on the Host (conflict or setup issue).
    Unavailable,
    /// Registered on the Host, but not enabled for remote control.
    Disabled,
}

impl SourceAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
            Self::Disabled => "disabled",
        }
    }
}

impl From<whalerein_proto::SourceAvailability> for SourceAvailability {
    fn from(value: whalerein_proto::SourceAvailability) -> Self {
        match value {
            whalerein_proto::SourceAvailability::SourceOnline => Self::Online,
            whalerein_proto::SourceAvailability::SourceOffline => Self::Offline,
            whalerein_proto::SourceAvailability::SourceStale => Self::Stale,
            whalerein_proto::SourceAvailability::Unavailable => Self::Unavailable,
            whalerein_proto::SourceAvailability::Disabled => Self::Disabled,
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

mod diagnostics;
mod model;
mod observation;
mod pairing;
mod push;
mod remote;
#[cfg(test)]
mod tests;

pub use diagnostics::*;
pub use model::*;
pub use observation::*;
use pairing::hex_bytes;
pub use pairing::*;
pub use push::*;
pub use remote::*;
