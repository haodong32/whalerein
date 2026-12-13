//! Session list and workspace grouping snapshot types.

use serde::{Deserialize, Serialize};

use super::LoadStatus;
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
    /// Suggested parent directory for creating a new session on this Host.
    /// Derived by Core from recent workspaces across POSIX, Windows drive,
    /// and UNC paths so platform shells do not re-implement path parsing.
    pub suggested_create_cwd: String,
}
