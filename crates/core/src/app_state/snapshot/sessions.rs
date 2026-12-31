//! Session list and workspace summary snapshot types.

use serde::{Deserialize, Serialize};

use crate::app_state::error::AppError;

// ---------------------------------------------------------------------------
// Session list
// ---------------------------------------------------------------------------

/// User-facing status projected by Core for one session list row.
///
/// Priority order (highest first):
/// `NeedsConfirmation > Running > Queued > Unread > Idle`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum SessionStatus {
    NeedsConfirmation,
    Running,
    Queued,
    Unread,
    #[default]
    Idle,
}

/// One row of the session switcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionRow {
    pub host_id: String,
    pub session_id: String,
    /// Deterministic opaque routing key (`whalerein/push-route/v1`) projected by
    /// Core from the owning Host's fingerprint (falling back to `host_id`) and
    /// `session_id`, so shells never recompute or join Host fingerprints.
    #[serde(default)]
    pub route_key: String,
    /// Resolved display label of the owning Host (`display_name` when non-empty,
    /// otherwise `host_id`).
    #[serde(default)]
    pub host_label: String,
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
    /// Display name of the owning Agent, resolved from the checked source
    /// catalog. Absent when the catalog did not describe this Agent.
    pub agent_name: Option<String>,
    /// Product presentation key of the owning Agent (`codex`, `dsh`, ...).
    pub agent_origin: Option<String>,
    /// Last path component of `cwd`, resolved by Core so shells never parse
    /// Host paths. Absent when the Session has no working directory.
    pub workspace_name: Option<String>,
    /// Fork is offered only when the Source advertised it for this session.
    pub can_fork: bool,
    /// Single Core-owned status badge for the session list.
    pub status: SessionStatus,
    /// True when the row belongs to the pinned active section
    /// (`NeedsConfirmation` or `Running`).
    ///
    /// `rows` is already ordered active-first, so a shell partitions the single
    /// row list on this flag instead of re-deriving the pinned status from the
    /// badge.
    #[serde(default)]
    pub pinned: bool,
    /// True when this session has at least one failed or uncertain local
    /// outbox submission awaiting retry or recovery.
    #[serde(default)]
    pub has_failed_send: bool,
}

impl SessionRow {
    pub fn scoped_id(&self) -> String {
        format!("{}/{}", self.host_id, self.session_id)
    }
}

impl SessionStatus {
    /// Whether this status belongs to the pinned active section.
    ///
    /// The session switcher renders running turns and rows waiting for the user
    /// above the Recent section, so Core projects the decision once on every
    /// row instead of letting each shell re-derive it from the status badge.
    pub fn is_pinned(self) -> bool {
        matches!(self, Self::NeedsConfirmation | Self::Running)
    }
}

/// One explicit display state for the session list.
///
/// `Loading` is an initial load with no cached rows. `Empty` is only a
/// confirmed ready Host with zero rows. `Failed` requires an error with no
/// rows; an error that still has cached rows projects `Content`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum SessionListDisplayState {
    #[default]
    Loading,
    Content,
    Empty,
    Failed,
}

/// Why a completed session-list page has no visible rows.
///
/// The display state stays `Empty` so shells keep one empty-state branch, but
/// an unfiltered "no sessions yet" message is only correct when the Host really
/// has no sessions. This reason lets every shell render the matching filtered
/// or archived-only copy instead of misreporting a filtered result as an empty
/// computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum SessionListEmptyReason {
    /// An Agent/workspace filter or a search query matched nothing.
    Filtered,
    /// The matches exist only among archived sessions, which are hidden.
    ArchivedOnly,
    /// The Hub is reachable, but no Agent is enabled on this computer.
    NoEnabledAgents,
}

/// One Agent registered on the Host, including its current availability state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionListAgentSummary {
    pub agent_id: String,
    pub name: String,
    pub origin: Option<String>,
    pub is_online: bool,
    #[serde(default)]
    pub availability: super::AgentAvailability,
    pub needs_confirmation_count: u32,
}

/// One project row projected from the Host's workspace summaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct WorkspaceSummaryView {
    pub cwd: String,
    pub name: String,
    pub instance_id: String,
    pub session_count: u32,
    pub active_count: u32,
    pub latest_updated_at_unix_ms: i64,
}

/// One Projects-mode section Core projects from the Host's workspaces.
///
/// The one flat section keeps the stable id `projects.all`. A Multi-Agent Host
/// with no Agent filter splits the workspaces per checked Agent (the id is the
/// `agent_id`) and collects workspaces whose Agent is not in the checked
/// catalog into `projects.other`. Shells render the sections in this order and
/// never group workspaces themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionProjectSectionView {
    pub id: String,
    /// Agent header for a per-Agent section; `None` for the flat and "other"
    /// sections.
    pub agent: Option<SessionListAgentSummary>,
    pub projects: Vec<WorkspaceSummaryView>,
}

/// One Multi-Agent filter chip the switcher renders.
///
/// `id` is the `agent_id`, or the stable `sessions.filter.all` id for the
/// synthetic All chip. The All chip carries no `title` because its label is
/// shell-localized; every other chip carries the checked Agent's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionAgentChipView {
    pub id: String,
    pub title: Option<String>,
    pub is_online: bool,
    /// True when the Agent needs confirmation and the chip is not the selected
    /// filter (the switcher shows an amber dot).
    pub needs_attention: bool,
    pub is_selected: bool,
    pub is_all: bool,
}

/// Recent workspaces for one create-sheet ordering.
///
/// Core projects one variant per checked Agent plus one unprioritized variant
/// (`agent_id: None`), each deduplicated by working directory and capped at
/// [`crate::app_state::policy::RECENT_WORKSPACE_LIMIT`]. The create sheet
/// selects the variant matching its current Agent instead of reordering rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct RecentWorkspacesView {
    /// Agent whose workspaces are ordered first; `None` keeps Core's list order.
    pub agent_id: Option<String>,
    pub workspaces: Vec<WorkspaceSummaryView>,
}

/// The one connection presentation every surface renders.
///
/// Two layers feed it: the authoritative transport state (shared by the whole
/// app) and the current page's alignment progress (`Syncing`). Shells never
/// derive their own copy.
///
/// Projected by Core from the Host monitor state, the session-list inventory
/// (cached versus authoritative) and the failure evidence, so no shell joins
/// the shell and session-list stores to decide what to render.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum SessionConnectionPresentation {
    Healthy {
        /// Online Agent count, absent until a live inventory loaded.
        agent_count: Option<u32>,
    },
    Degraded {
        agent_count: Option<u32>,
    },
    #[default]
    Connecting,
    Reconnecting,
    /// The Host link is healthy and the page is still aligning its content
    /// (WatchSession / ReadHistory / inventory). Distinct from a transport
    /// reconnect: nothing is broken, data is catching up.
    Syncing,
    HostOffline {
        cached: bool,
    },
    /// The Host is reachable but every checked Agent is offline.
    AgentOffline {
        /// The Agent name when the Host has exactly one checked Agent.
        name: Option<String>,
    },
    Terminal {
        /// Lowercased terminal failure code reported by Core.
        code: String,
    },
}

/// Session switcher snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionListSnapshot {
    pub revision: u64,
    pub host_id: String,
    pub display_state: SessionListDisplayState,
    pub error: Option<AppError>,
    pub rows: Vec<SessionRow>,
    pub workspaces: Vec<WorkspaceSummaryView>,
    pub agents: Vec<SessionListAgentSummary>,
    pub is_multi_agent: bool,
    pub agent_filter: Option<String>,
    pub cwd_filter: Option<String>,
    pub showing_cached: bool,
    pub complete: bool,
    pub has_more: bool,
    pub loading_more: bool,
    pub query: String,
    pub shows_archived: bool,
    pub archived_count: u32,
    /// Why a completed page has no visible rows. `None` when the page still has
    /// rows or the Host genuinely has no sessions.
    pub empty_reason: Option<SessionListEmptyReason>,
    /// Suggested parent directory for creating a new session on this Host.
    /// Derived by Core from recent workspaces across POSIX, Windows drive,
    /// and UNC paths so platform shells do not re-implement path parsing.
    pub suggested_create_cwd: String,
    /// The remembered create-sheet Agent for this Host, projected only while
    /// the Host still lists it. `None` means there is no usable memory.
    #[serde(default)]
    pub create_agent_id: Option<String>,
    /// The remembered create-sheet working directory for this Host, falling
    /// back to `suggested_create_cwd`. `None` only when neither exists.
    #[serde(default)]
    pub create_cwd: Option<String>,
    /// True when the user explicitly chose "Use Agent default" for this Host on
    /// the last confirmed create. This is distinct from having no memory, which
    /// is what the removed shell-side memory encoded separately.
    #[serde(default)]
    pub create_cwd_explicit_default: bool,
    /// Multi-Agent filter chips in display order (`[All, Agent…]`). Empty on a
    /// single-Agent Host.
    #[serde(default)]
    pub agent_chips: Vec<SessionAgentChipView>,
    /// Projects-mode sections in display order. Always carries at least the
    /// flat `projects.all` section.
    #[serde(default)]
    pub project_sections: Vec<SessionProjectSectionView>,
    /// Recent create-sheet workspaces, one ordering per checked Agent plus the
    /// unprioritized order.
    #[serde(default)]
    pub recent_workspaces: Vec<RecentWorkspacesView>,
    /// Connection badge for this Host, joined by Core from the Host monitor and
    /// this list's inventory state.
    #[serde(default)]
    pub connection_presentation: SessionConnectionPresentation,
}
