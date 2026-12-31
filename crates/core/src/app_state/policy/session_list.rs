//! Session list filtering, sorting, and workspace summary policy.

use std::collections::HashSet;

use crate::api::SessionSummary;
use crate::app_state::snapshot::{
    AgentAvailability, AttentionSessionTarget, HostConnectionState, HostRow, RecentWorkspacesView,
    SessionAgentChipView, SessionConnectionPresentation, SessionListAgentSummary,
    SessionListDisplayState, SessionListEmptyReason, SessionProjectSectionView, SessionRef,
    SessionRow, SessionStatus, WorkspaceSummaryView,
};

/// Stable id of the synthetic "All Agents" filter chip.
pub(crate) const AGENT_CHIP_ALL_ID: &str = "sessions.filter.all";
/// Stable id of the flat Projects section (single-Agent Host or active filter).
pub(crate) const PROJECTS_ALL_SECTION_ID: &str = "projects.all";
/// Stable id of the Projects section for workspaces without a checked Agent.
pub(crate) const PROJECTS_OTHER_SECTION_ID: &str = "projects.other";
/// Recent create-sheet workspaces Core projects per Agent ordering.
pub(crate) const RECENT_WORKSPACE_LIMIT: usize = 8;

/// Whether a Host catalog entry is an enabled Agent that routed operations
/// may select. Disabled rows are metadata for the Agents status list only.
pub(crate) fn agent_is_enabled(agent: &SessionListAgentSummary) -> bool {
    agent.availability != AgentAvailability::Disabled
}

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
            route_key: crate::app_state::session_route_key(host_id, "", &summary.session_id),
            host_label: host_id.to_owned(),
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
            agent_name: None,
            agent_origin: None,
            workspace_name: (!summary.cwd.trim().is_empty()).then(|| display_name(&summary.cwd)),
            can_fork: summary
                .source_capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.session_fork),
            status,
            pinned: status.is_pinned(),
            has_failed_send: false,
        }
    }
}

pub(crate) fn display_name(path: &str) -> String {
    // A Project path can come from a Windows Host even when this client runs
    // on Unix, so both separators name the last component.
    let separator = |character: char| character == '/' || character == '\\';
    let trimmed = path.trim_matches(separator);
    match trimmed.rsplit(separator).next() {
        Some(component) if !component.is_empty() => component.to_owned(),
        _ => path.to_owned(),
    }
}

impl SessionRow {
    /// Whether one row passes every store-level filter.
    ///
    /// The Host applies the same query/cwd/archive filters before slicing, but
    /// the cached-first paint and the offline fallback still filter locally.
    pub(crate) fn matches_filters(
        &self,
        agent_filter: Option<&str>,
        cwd_filter: Option<&str>,
        query: &str,
        shows_archived: bool,
    ) -> bool {
        if agent_filter.is_some_and(|agent| self.instance_id != agent) {
            return false;
        }
        if cwd_filter.is_some_and(|cwd| self.cwd != cwd) {
            return false;
        }
        if !shows_archived && self.archived {
            return false;
        }
        crate::api::matches_session_query(&self.title, &self.cwd, query)
    }
}

/// Active first, then most recently updated, then stable id.
pub(crate) fn sort_session_rows(rows: &mut [SessionRow]) {
    rows.sort_by(|left, right| {
        let left_active = left.pinned;
        let right_active = right.pinned;
        right_active
            .cmp(&left_active)
            .then_with(|| right.updated_at_unix_ms.cmp(&left.updated_at_unix_ms))
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
}

/// The one session the user should open next while another turn waits on them.
///
/// Scans the Host-scoped inventory without applying the switcher's search,
/// Agent/workspace or archived filters, so a filtered list can never hide the
/// session that needs attention. The current open session is excluded, only
/// `NeedsConfirmation` rows qualify, and ordering is deterministic: most
/// recently updated first, then the smaller `session_id`. `None` means the open
/// session is the only one waiting on the user.
pub(crate) fn select_next_attention_session<'a>(
    current: &SessionRef,
    inventory: impl Iterator<Item = &'a SessionRow>,
) -> Option<AttentionSessionTarget> {
    inventory
        .filter(|row| {
            row.status == SessionStatus::NeedsConfirmation
                && (row.host_id.as_str(), row.session_id.as_str())
                    != (current.host_id.as_str(), current.session_id.as_str())
        })
        .min_by(|left, right| {
            right
                .updated_at_unix_ms
                .cmp(&left.updated_at_unix_ms)
                .then_with(|| left.session_id.cmp(&right.session_id))
        })
        .map(|row| AttentionSessionTarget {
            session: SessionRef::new(row.host_id.clone(), row.session_id.clone()),
            title: row.title.clone(),
        })
}

/// Multi-Agent filter chips in display order.
///
/// The synthetic All chip keeps the stable [`AGENT_CHIP_ALL_ID`] id and leaves
/// its `title` absent: that one label is shell-localized. Offline Agents are
/// projected with `is_online: false`, and a pending confirmation turns into
/// `needs_attention` only while another Agent filter hides it.
pub(crate) fn project_agent_chips(
    agents: &[SessionListAgentSummary],
    agent_filter: Option<&str>,
    is_multi_agent: bool,
) -> Vec<SessionAgentChipView> {
    let enabled: Vec<&SessionListAgentSummary> = agents
        .iter()
        .filter(|agent| agent_is_enabled(agent))
        .collect();
    if !is_multi_agent || enabled.is_empty() {
        return Vec::new();
    }
    let mut chips = Vec::with_capacity(enabled.len() + 1);
    chips.push(SessionAgentChipView {
        id: AGENT_CHIP_ALL_ID.to_owned(),
        title: None,
        is_online: enabled.iter().any(|agent| agent.is_online),
        needs_attention: false,
        is_selected: agent_filter.is_none(),
        is_all: true,
    });
    chips.extend(enabled.into_iter().map(|agent| SessionAgentChipView {
        id: agent.agent_id.clone(),
        title: Some(agent.name.clone()),
        is_online: agent.is_online,
        needs_attention: agent_filter != Some(agent.agent_id.as_str())
            && agent.needs_confirmation_count > 0,
        is_selected: agent_filter == Some(agent.agent_id.as_str()),
        is_all: false,
    }));
    chips
}

/// Projects-mode sections in display order.
///
/// Agent grouping exists only for a Multi-Agent Host with no active Agent
/// filter; every other case keeps Core's workspace order as one flat
/// [`PROJECTS_ALL_SECTION_ID`] section. Workspaces whose Agent is not in the
/// checked catalog are collected into [`PROJECTS_OTHER_SECTION_ID`] instead of
/// being dropped.
pub(crate) fn project_project_sections(
    workspaces: &[WorkspaceSummaryView],
    agents: &[SessionListAgentSummary],
    is_multi_agent: bool,
    agent_filter: Option<&str>,
) -> Vec<SessionProjectSectionView> {
    let enabled_agents: Vec<&SessionListAgentSummary> = agents
        .iter()
        .filter(|agent| agent_is_enabled(agent))
        .collect();
    if !is_multi_agent || agent_filter.is_some() || enabled_agents.is_empty() {
        return vec![SessionProjectSectionView {
            id: PROJECTS_ALL_SECTION_ID.to_owned(),
            agent: None,
            projects: workspaces.to_vec(),
        }];
    }
    let mut sections: Vec<SessionProjectSectionView> = enabled_agents
        .iter()
        .filter_map(|agent| {
            let projects: Vec<WorkspaceSummaryView> = workspaces
                .iter()
                .filter(|workspace| workspace.instance_id == agent.agent_id)
                .cloned()
                .collect();
            (!projects.is_empty()).then(|| SessionProjectSectionView {
                id: agent.agent_id.clone(),
                agent: Some((*agent).clone()),
                projects,
            })
        })
        .collect();
    let known: HashSet<&str> = enabled_agents
        .iter()
        .map(|agent| agent.agent_id.as_str())
        .collect();
    let remaining: Vec<WorkspaceSummaryView> = workspaces
        .iter()
        .filter(|workspace| !known.contains(workspace.instance_id.as_str()))
        .cloned()
        .collect();
    if !remaining.is_empty() {
        sections.push(SessionProjectSectionView {
            id: PROJECTS_OTHER_SECTION_ID.to_owned(),
            agent: None,
            projects: remaining,
        });
    }
    sections
}

/// Deduplicate workspaces by working directory, optionally prioritizing one
/// Agent's workspaces, and cap the result at [`RECENT_WORKSPACE_LIMIT`].
///
/// The prioritizing Agent's workspaces come first in Core's order; each
/// directory appears once, so a directory shared by two Agents uses the
/// prioritized Agent's row.
fn recent_workspaces_for(
    workspaces: &[WorkspaceSummaryView],
    prioritize: Option<&str>,
) -> Vec<WorkspaceSummaryView> {
    let mut ordered: Vec<&WorkspaceSummaryView> = workspaces.iter().collect();
    if let Some(agent_id) = prioritize {
        // Stable: both partitions keep Core's list order.
        ordered.sort_by_key(|workspace| workspace.instance_id != agent_id);
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut result: Vec<WorkspaceSummaryView> = Vec::new();
    for workspace in ordered {
        if !seen.insert(workspace.cwd.as_str()) {
            continue;
        }
        result.push(workspace.clone());
        if result.len() == RECENT_WORKSPACE_LIMIT {
            break;
        }
    }
    result
}

/// Recent create-sheet workspaces: one ordering per checked Agent plus Core's
/// unprioritized order.
pub(crate) fn project_recent_workspaces(
    workspaces: &[WorkspaceSummaryView],
    agents: &[SessionListAgentSummary],
) -> Vec<RecentWorkspacesView> {
    let mut agent_ids: Vec<&str> = agents
        .iter()
        .filter(|agent| agent_is_enabled(agent))
        .map(|agent| agent.agent_id.as_str())
        .collect();
    for workspace in workspaces {
        let instance_id = workspace.instance_id.as_str();
        let known = agents.iter().any(|agent| agent.agent_id == instance_id);
        if !instance_id.is_empty() && !known && !agent_ids.contains(&instance_id) {
            agent_ids.push(instance_id);
        }
    }
    let mut variants = Vec::with_capacity(agent_ids.len() + 1);
    variants.push(RecentWorkspacesView {
        agent_id: None,
        workspaces: recent_workspaces_for(workspaces, None),
    });
    for agent_id in agent_ids {
        variants.push(RecentWorkspacesView {
            agent_id: Some(agent_id.to_owned()),
            workspaces: recent_workspaces_for(workspaces, Some(agent_id)),
        });
    }
    variants
}

/// Host reachability the session-list badge renders, projected from the typed
/// connection state plus the terminal code.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HostReachability {
    Unknown,
    Connecting,
    Connected,
    Reconnecting,
    Offline,
    Terminal(String),
}

impl HostReachability {
    fn is_online(&self) -> bool {
        matches!(self, Self::Connected)
    }
}

/// Project the session-list connection badge.
///
/// Cached rows never carry a live Agent inventory, so Agent counts stay absent
/// until a live response arrives and the badge shows `Connecting` while the
/// initial handshake or sync is still in flight. A failed refresh over cached
/// rows keeps reporting the Host instead of a stale "0 Agents".
pub(crate) fn session_connection_presentation(
    host: Option<&HostRow>,
    showing_cached: bool,
    display_state: SessionListDisplayState,
    has_error: bool,
    agents: &[SessionListAgentSummary],
) -> SessionConnectionPresentation {
    let Some(host) = host else {
        return SessionConnectionPresentation::Connecting;
    };
    let has_host_snapshot =
        host.connection != HostConnectionState::NeverOpened || host.connection_code.is_some();
    let reachability = if !has_host_snapshot {
        // The Cloud directory says the Host is online before the monitor opened
        // its connection, so only the presence hint is available.
        if host.online {
            HostReachability::Connected
        } else {
            HostReachability::Offline
        }
    } else if let Some(code) = host
        .connection_code
        .as_deref()
        .filter(|code| !code.is_empty())
    {
        HostReachability::Terminal(code.to_ascii_lowercase())
    } else {
        match host.connection {
            HostConnectionState::NeverOpened => HostReachability::Unknown,
            HostConnectionState::Disconnected => HostReachability::Offline,
            HostConnectionState::Connecting => HostReachability::Connecting,
            HostConnectionState::Connected => HostReachability::Connected,
            HostConnectionState::Reconnecting => HostReachability::Reconnecting,
            HostConnectionState::Offline => HostReachability::Offline,
            HostConnectionState::Revoked => HostReachability::Terminal("revoked".to_owned()),
        }
    };
    let inventory_loaded = !showing_cached
        && matches!(
            display_state,
            SessionListDisplayState::Content | SessionListDisplayState::Empty
        );
    let has_failed = display_state == SessionListDisplayState::Failed || has_error;
    let awaiting_initial_sync = reachability.is_online()
        && !has_failed
        && ((!has_host_snapshot && !inventory_loaded) || showing_cached);
    if awaiting_initial_sync {
        // The Host link is already connected; only this page's inventory is
        // still aligning. Reporting `Connecting` here made a healthy transport
        // look broken and delayed the badge until the list query finished.
        return SessionConnectionPresentation::Syncing;
    }
    let inventory = inventory_loaded.then_some(agents);
    match reachability {
        HostReachability::Connected => {
            // The session-list header badge reports Hub connectivity only.
            // Per-Agent online/offline/unavailable/disabled states live in the
            // Agents status list so an offline or disabled Agent never makes
            // a connected computer look offline.
            let Some(agents) = inventory else {
                return SessionConnectionPresentation::Healthy { agent_count: None };
            };
            let online = agents.iter().filter(|agent| agent.is_online).count() as u32;
            SessionConnectionPresentation::Healthy {
                agent_count: Some(online),
            }
        }
        HostReachability::Reconnecting => SessionConnectionPresentation::Reconnecting,
        HostReachability::Unknown | HostReachability::Connecting => {
            SessionConnectionPresentation::Connecting
        }
        HostReachability::Offline => SessionConnectionPresentation::HostOffline {
            cached: showing_cached,
        },
        HostReachability::Terminal(code) => SessionConnectionPresentation::Terminal { code },
    }
}

/// Classify why a completed session-list page has no visible rows.
///
/// Returning `None` means the Host genuinely has no sessions, so shells keep
/// the unfiltered "no sessions yet" copy. `ArchivedOnly` wins over `Filtered`
/// because the archived toggle is the direct way to reveal those rows; the
/// filter is still visible in the toolbar.
pub(crate) fn session_list_empty_reason(
    complete: bool,
    visible_rows: usize,
    filter_active: bool,
    shows_archived: bool,
    archived_count: u32,
) -> Option<SessionListEmptyReason> {
    if !complete || visible_rows > 0 {
        return None;
    }
    if !shows_archived && archived_count > 0 {
        return Some(SessionListEmptyReason::ArchivedOnly);
    }
    filter_active.then_some(SessionListEmptyReason::Filtered)
}

/// Locally project workspace summaries from cached rows.
///
/// Used for the cache-first paint; page responses replace it with the Host's
/// authoritative projection.
pub(crate) fn project_workspace_summaries(rows: &[SessionRow]) -> Vec<WorkspaceSummaryView> {
    use std::collections::BTreeMap;

    struct Accumulator {
        session_count: u32,
        active_count: u32,
        latest: i64,
    }

    let mut grouped: BTreeMap<(String, String), Accumulator> = BTreeMap::new();
    for row in rows {
        let cwd = row.cwd.trim();
        if cwd.is_empty() {
            continue;
        }
        let accumulator = grouped
            .entry((row.instance_id.clone(), cwd.to_string()))
            .or_insert(Accumulator {
                session_count: 0,
                active_count: 0,
                latest: i64::MIN,
            });
        accumulator.session_count += 1;
        if row.status == SessionStatus::NeedsConfirmation || row.status == SessionStatus::Running {
            accumulator.active_count += 1;
        }
        accumulator.latest = accumulator.latest.max(row.updated_at_unix_ms);
    }
    let mut summaries: Vec<WorkspaceSummaryView> = grouped
        .into_iter()
        .map(|((instance_id, cwd), accumulator)| WorkspaceSummaryView {
            name: display_name(&cwd),
            cwd,
            instance_id,
            session_count: accumulator.session_count,
            active_count: accumulator.active_count,
            latest_updated_at_unix_ms: accumulator.latest,
        })
        .collect();
    summaries.sort_by(|left, right| {
        right
            .latest_updated_at_unix_ms
            .cmp(&left.latest_updated_at_unix_ms)
            .then_with(|| left.instance_id.cmp(&right.instance_id))
            .then_with(|| left.cwd.cmp(&right.cwd))
    });
    summaries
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

/// Suggest a create-session base directory from the most recent workspaces.
pub(crate) fn suggested_create_cwd(workspaces: &[WorkspaceSummaryView]) -> String {
    let recent: Vec<&str> = workspaces
        .iter()
        .map(|workspace| workspace.cwd.as_str())
        .take(8)
        .collect();
    common_parent_path(&recent)
}

/// Create-sheet seed projected from one Host's remembered create preference.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CreateSeed {
    /// The remembered Agent, projected only while its row still exists.
    pub agent_id: Option<String>,
    /// The remembered cwd, or the recent-workspace suggestion as a fallback.
    pub cwd: Option<String>,
    /// True when the user explicitly chose "Use Agent default", which is not
    /// the same as having no memory yet.
    pub explicit_default: bool,
}

/// Resolve one Host's create-sheet seed.
///
/// Recording only happens on a confirmed create, so a remembered Agent is
/// projected only while the Host still lists it. The directory prefers the
/// remembered cwd and otherwise falls back to the same recent-workspace
/// suggestion the custom-path row already uses; with no recent workspace there
/// is nothing to suggest, which keeps a fresh Host on the Agent default.
pub(crate) fn resolve_create_seed(
    remembered: Option<(&str, &str)>,
    agents: &[SessionListAgentSummary],
    suggested_cwd: Option<&str>,
) -> CreateSeed {
    let explicit_default = remembered.is_some_and(|(_, cwd)| cwd.is_empty());
    let agent_id = remembered
        .map(|(agent, _)| agent)
        .filter(|agent| {
            !agent.is_empty()
                && agents
                    .iter()
                    .any(|row| row.agent_id.as_str() == *agent && agent_is_enabled(row))
        })
        .map(str::to_owned);
    let cwd = remembered
        .map(|(_, cwd)| cwd)
        .filter(|cwd| !cwd.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            suggested_cwd
                .filter(|cwd| !cwd.is_empty())
                .map(str::to_owned)
        });
    CreateSeed {
        agent_id,
        cwd,
        explicit_default,
    }
}
