//! Session list filtering, sorting, and workspace grouping policy.

use crate::api::SessionSummary;
use crate::app_state::snapshot::{SessionRow, SessionStatus, WorkspaceGroupView};

// ---------------------------------------------------------------------------
// Session list projection
// ---------------------------------------------------------------------------

/// Compute the single user-facing status for one session list row.
///
/// Priority: `NeedsConfirmation > Running > Queued > Unread > Idle`.
pub(crate) fn session_status(
    needs_confirmation: bool,
    running: bool,
    queued_prompts: u32,
    updated_at_unix_ms: i64,
    seen_at_unix_ms: i64,
) -> SessionStatus {
    if needs_confirmation {
        SessionStatus::NeedsConfirmation
    } else if running {
        SessionStatus::Running
    } else if queued_prompts > 0 {
        SessionStatus::Queued
    } else if seen_at_unix_ms > 0 && updated_at_unix_ms > seen_at_unix_ms {
        SessionStatus::Unread
    } else {
        SessionStatus::Idle
    }
}

impl SessionRow {
    pub(crate) fn from_summary(
        host_id: &str,
        summary: &SessionSummary,
        seen_at_unix_ms: i64,
    ) -> Self {
        let status = session_status(
            summary.needs_confirmation,
            summary.running,
            summary.queued_prompts,
            summary.updated_at_unix_ms,
            seen_at_unix_ms,
        );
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
            status,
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

fn is_windows_drive_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn workspace_key(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return WorkspaceGroupView::OTHER_GROUP_ID.to_owned();
    }
    // A trailing separator names the same directory; without normalizing it
    // the switcher renders duplicate groups for one workspace. Preserve root
    // directories (`/` and Windows drive roots like `C:\`) so a root is never
    // collapsed into an empty string or drive-relative `C:`.
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        if trimmed.starts_with('/') {
            return "/".to_owned();
        }
        return trimmed.to_owned();
    }
    if trimmed.len() > 2 && is_windows_drive_prefix(stripped) {
        return format!("{stripped}\\");
    }
    stripped.to_owned()
}

pub(super) fn display_name(path: &str) -> String {
    // A Project path can come from a Windows Host even when this client runs
    // on Unix, so both separators name the last component.
    let separator = |character: char| character == '/' || character == '\\';
    let trimmed = path.trim_matches(separator);
    match trimmed.rsplit(separator).next() {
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedPath<'a> {
    Unc {
        server: &'a str,
        share: &'a str,
        parts: Vec<&'a str>,
    },
    Drive {
        drive: &'a str,
        parts: Vec<&'a str>,
    },
    Posix {
        parts: Vec<&'a str>,
    },
}

fn parse_path(raw: &str) -> ParsedPath<'_> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix(r"\\")
        .or_else(|| trimmed.strip_prefix("//"))
    {
        let mut segments = rest
            .split(['/', '\\'])
            .filter(|segment| !segment.is_empty());
        if let (Some(server), Some(share)) = (segments.next(), segments.next()) {
            return ParsedPath::Unc {
                server,
                share,
                parts: segments.collect(),
            };
        }
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &trimmed[..2];
        let rest = &trimmed[2..];
        let parts = rest
            .split(['/', '\\'])
            .filter(|segment| !segment.is_empty())
            .collect();
        return ParsedPath::Drive { drive, parts };
    }
    let parts = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    ParsedPath::Posix { parts }
}

fn format_parent(kind: &ParsedPath<'_>, parts: &[&str]) -> String {
    match kind {
        ParsedPath::Unc { server, share, .. } => {
            if parts.is_empty() {
                format!(r"\\{server}\{share}\")
            } else {
                format!(r"\\{server}\{share}\{}\", parts.join(r"\"))
            }
        }
        ParsedPath::Drive { drive, .. } => {
            if parts.is_empty() {
                format!(r"{drive}\")
            } else {
                format!(r"{drive}\{}\", parts.join(r"\"))
            }
        }
        ParsedPath::Posix { .. } => {
            if parts.is_empty() {
                "/".to_owned()
            } else {
                format!("/{}/", parts.join("/"))
            }
        }
    }
}

fn parent_of_single(parsed: &ParsedPath<'_>) -> String {
    let parts = match parsed {
        ParsedPath::Unc { parts, .. }
        | ParsedPath::Drive { parts, .. }
        | ParsedPath::Posix { parts } => parts,
    };
    let parent_len = parts.len().saturating_sub(1);
    format_parent(parsed, &parts[..parent_len])
}

/// Derive a suggested parent directory from recent workspace paths.
///
/// When multiple paths share a root (POSIX, same Windows drive, or same UNC
/// share), returns their longest common parent directory. When all paths are
/// identical (or only one exists), steps up to its parent directory. When
/// paths span different roots (e.g. `C:\` and `D:\`), falls back to the parent
/// of the most recent path so the suggestion is always a valid Host directory.
pub(super) fn common_parent_path(paths: &[&str]) -> String {
    let Some(first_raw) = paths.first().copied() else {
        return "/".to_owned();
    };
    let first = parse_path(first_raw);
    let mut common: Vec<&str> = match &first {
        ParsedPath::Unc { parts, .. }
        | ParsedPath::Drive { parts, .. }
        | ParsedPath::Posix { parts } => parts.clone(),
    };
    let mut diverged = false;

    for raw in &paths[1..] {
        let other = parse_path(raw);
        let (other_parts, case_insensitive) = match (&first, &other) {
            (
                ParsedPath::Unc {
                    server: ls,
                    share: lsh,
                    ..
                },
                ParsedPath::Unc {
                    server: rs,
                    share: rsh,
                    parts,
                },
            ) if ls.eq_ignore_ascii_case(rs) && lsh.eq_ignore_ascii_case(rsh) => (parts, true),
            (ParsedPath::Drive { drive: ld, .. }, ParsedPath::Drive { drive: rd, parts })
                if ld.eq_ignore_ascii_case(rd) =>
            {
                (parts, true)
            }
            (ParsedPath::Posix { .. }, ParsedPath::Posix { parts }) => (parts, false),
            _ => return parent_of_single(&first),
        };
        let shared = common
            .iter()
            .zip(other_parts.iter())
            .take_while(|(left, right)| {
                if case_insensitive {
                    left.eq_ignore_ascii_case(right)
                } else {
                    left == right
                }
            })
            .count();
        if shared < common.len() || shared < other_parts.len() {
            diverged = true;
        }
        common.truncate(shared);
    }

    if !diverged {
        common.pop();
    }
    format_parent(&first, &common)
}

/// Suggest a create-session base directory from the most recent workspace groups.
pub(crate) fn suggested_create_cwd(groups: &[WorkspaceGroupView]) -> String {
    let recent: Vec<&str> = groups
        .iter()
        .filter_map(|group| group.path.as_deref())
        .take(8)
        .collect();
    common_parent_path(&recent)
}
