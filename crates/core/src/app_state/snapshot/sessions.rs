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
}

impl SessionRow {
    pub fn scoped_id(&self) -> String {
        format!("{}/{}", self.host_id, self.session_id)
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
}

/// One checked Agent in the session list's Agent switcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionListAgentSummary {
    pub agent_id: String,
    pub name: String,
    pub origin: Option<String>,
    pub is_online: bool,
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
}
