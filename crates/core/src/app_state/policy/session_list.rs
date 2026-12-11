//! Session list filtering, sorting, and workspace grouping policy.

use crate::api::SessionSummary;
use crate::app_state::snapshot::{SessionRow, WorkspaceGroupView};

// ---------------------------------------------------------------------------
// Session list projection
// ---------------------------------------------------------------------------

impl SessionRow {
    pub(crate) fn from_summary(host_id: &str, summary: &SessionSummary) -> Self {
        Self {
            host_id: host_id.to_owned(),
            session_id: summary.session_id.clone(),
            title: summary.title.clone(),
            cwd: summary.cwd.clone(),
            created_at_unix_ms: summary.created_at_unix_ms,
            updated_at_unix_ms: summary.updated_at_unix_ms,
            running: summary.running,
            agent_available: summary.agent_available,
            blank: summary.blank,
            archived: summary.archived,
            queued_prompts: summary.queued_prompts,
            instance_id: summary.instance_id.clone(),
            can_fork: summary
                .source_capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.session_fork),
        }
    }
}

/// Most recent activity first, then stable id order.
fn newer_first(left: &SessionRow, right: &SessionRow) -> std::cmp::Ordering {
    right
        .updated_at_unix_ms
        .cmp(&left.updated_at_unix_ms)
        .then_with(|| left.session_id.cmp(&right.session_id))
}

fn workspace_key(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        WorkspaceGroupView::OTHER_GROUP_ID.to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(super) fn display_name(path: &str) -> String {
    let trimmed = path.trim_matches('/');
    match trimmed.rsplit('/').next() {
        Some(component) if !component.is_empty() => component.to_owned(),
        _ => path.to_owned(),
    }
}

impl WorkspaceGroupView {
    fn from_members(key: String, members: &[&SessionRow]) -> Self {
        let (name, path) = if key == Self::OTHER_GROUP_ID {
            ("Other".to_owned(), None)
        } else {
            (display_name(&key), Some(key.clone()))
        };
        Self {
            id: key,
            name,
            path,
            session_ids: members.iter().map(|row| row.session_id.clone()).collect(),
        }
    }

    fn latest(&self, rows: &[SessionRow]) -> i64 {
        self.session_ids
            .iter()
            .filter_map(|id| rows.iter().find(|row| &row.session_id == id))
            .map(|row| row.updated_at_unix_ms)
            .max()
            .unwrap_or(i64::MIN)
    }
}

/// Apply the archived/query filter, sort and group for the switcher.
pub(crate) fn project_session_list(
    rows: &[SessionRow],
    query: &str,
    shows_archived: bool,
) -> (Vec<SessionRow>, Vec<WorkspaceGroupView>, u32) {
    let archived_count = rows.iter().filter(|row| row.archived).count() as u32;
    let needle = query.trim().to_lowercase();
    let mut visible: Vec<SessionRow> = rows
        .iter()
        .filter(|row| shows_archived || !row.archived)
        .filter(|row| {
            needle.is_empty()
                || row.title.to_lowercase().contains(&needle)
                || row.cwd.to_lowercase().contains(&needle)
                || row.session_id.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect();
    visible.sort_by(newer_first);

    let mut order: Vec<String> = Vec::new();
    for row in &visible {
        let key = workspace_key(&row.cwd);
        if !order.contains(&key) {
            order.push(key);
        }
    }
    let mut groups: Vec<WorkspaceGroupView> = order
        .iter()
        .map(|key| {
            let members: Vec<&SessionRow> = visible
                .iter()
                .filter(|row| &workspace_key(&row.cwd) == key)
                .collect();
            WorkspaceGroupView::from_members(key.clone(), &members)
        })
        .collect();
    groups.sort_by(|left, right| {
        if left.id == WorkspaceGroupView::OTHER_GROUP_ID {
            return std::cmp::Ordering::Greater;
        }
        if right.id == WorkspaceGroupView::OTHER_GROUP_ID {
            return std::cmp::Ordering::Less;
        }
        right
            .latest(&visible)
            .cmp(&left.latest(&visible))
            .then_with(|| left.name.cmp(&right.name))
    });
    (visible, groups, archived_count)
}
