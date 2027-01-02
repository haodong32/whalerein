//! Session list store: Host-scoped inventory, pagination, filters and states.

use std::collections::HashMap;

use crate::api::{SessionList, SessionListRequest, SourceAvailability, SourceInstance};

use crate::app_state::error::AppError;
use crate::app_state::policy::{
    agent_is_enabled, project_agent_chips, project_project_sections, project_recent_workspaces,
    project_workspace_summaries, resolve_create_seed, session_connection_presentation,
    session_list_empty_reason, session_status, sort_session_rows, suggested_create_cwd,
};
use crate::app_state::snapshot::{
    HostRow, SessionConnectionPresentation, SessionListAgentSummary, SessionListDisplayState,
    SessionListEmptyReason, SessionListSnapshot, SessionRow, SessionStatus, WorkspaceSummaryView,
};
use crate::app_state::stores::op_fence::{OpFence, OpToken};

/// Host-scoped session inventory plus the current page window and filters.
///
/// The store owns the cursor and every list filter. A page response describes
/// the whole filtered inventory (`archived_count`, `workspaces`) while `rows`
/// holds the pages loaded so far; a first page replaces the window and a
/// load-more appends to it.
#[derive(Default)]
pub(crate) struct SessionListStore {
    revision: u64,
    /// Monotone counter incremented only when authoritative backend row data
    /// lands (`apply_page`, `sync_live_status`, `upsert_row`), independent of
    /// local UI transitions like `begin_load` or filter/search edits.
    data_generation: u64,
    load: OpFence,
    more: OpFence,
    host_id: String,
    host_fingerprint: String,
    host_label: String,
    display_state: SessionListDisplayState,
    error: Option<AppError>,
    rows: Vec<SessionRow>,
    /// Every row this store has observed for the active Host, independent of
    /// the current page window and filters. Opening a filtered-out session by
    /// identity still needs its title and live status.
    inventory: HashMap<String, SessionRow>,
    seen_at: HashMap<String, i64>,
    workspaces: Vec<WorkspaceSummaryView>,
    /// Authoritative Host-level workspace catalog independent of `cwd_filter`
    /// and `query`, so scoping to one project or searching never shrinks the
    /// workspace rail or projects directory before the next unfiltered page.
    host_workspaces: Vec<WorkspaceSummaryView>,
    agents: Vec<SessionListAgentSummary>,
    agent_filter: Option<String>,
    cwd_filter: Option<String>,
    query: String,
    shows_archived: bool,
    showing_cached: bool,
    complete: bool,
    no_enabled_agents: bool,
    cursor: Option<String>,
    has_more: bool,
    loading_more: bool,
    archived_count: u32,
    /// Remembered create-sheet `(agent_id, cwd)` for this Host, read from the
    /// instance cache. Empty strings mean "not chosen".
    create_preference: Option<(String, String)>,
    /// Monotone count of rows written locally (`insert_created`/`upsert_row`)
    /// without an authoritative page.
    local_row_epoch: u64,
    /// `local_row_epoch` captured when the current full load began.
    load_local_row_epoch: u64,
    /// Rows locally inserted/replaced since the current full load began, newest
    /// summary per session. A page requested before these writes is stale for
    /// them and must overlay them instead of dropping the rows. Each entry also
    /// tracks whether its workspace contribution still needs folding into the
    /// next accepted page catalog.
    local_rows_since_load: Vec<LocalRowWrite>,
    /// Connection badge for this Host. It depends on the shell store's Host
    /// connection state, so it is refreshed by
    /// [`crate::app_state::stores::AppState::reconcile_session_list_connection`]
    /// on every transition and bumped only when the projected value changes.
    connection_presentation: SessionConnectionPresentation,
    /// Last failed-session projection applied to rows/inventory plus the list
    /// revision it was applied at. When both the failed-id set and the list
    /// revision are unchanged, the `O(R + S)` row/inventory walk is skipped.
    failed_sends_applied: Option<(std::collections::HashSet<String>, u64)>,
    /// Cached next-attention projection keyed by `(list revision, open host,
    /// open session)`. The inventory-wide scan only runs when the list changed
    /// or the open session moved.
    attention_cache: Option<(
        u64,
        String,
        String,
        Option<crate::app_state::snapshot::AttentionSessionTarget>,
    )>,
    /// Test-only visit counters for the PERF-3 per-mutation scan regressions.
    #[cfg(test)]
    failed_sends_visits: usize,
    #[cfg(test)]
    attention_visits: usize,
}

impl SessionListStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn data_generation(&self) -> u64 {
        self.data_generation
    }

    #[cfg(test)]
    pub(crate) fn reset_perf_counters(&mut self) {
        self.failed_sends_visits = 0;
        self.attention_visits = 0;
    }

    #[cfg(test)]
    pub(crate) fn perf_failed_sends_visits(&self) -> usize {
        self.failed_sends_visits
    }

    #[cfg(test)]
    pub(crate) fn perf_attention_visits(&self) -> usize {
        self.attention_visits
    }

    /// The single next session needing attention, excluding the open one.
    /// PERF-3 routes this through the store so scans are countable and can be
    /// cached against the store revision.
    pub(crate) fn next_attention_session(
        &mut self,
        open: &crate::app_state::snapshot::SessionRef,
    ) -> Option<crate::app_state::snapshot::AttentionSessionTarget> {
        if let Some((revision, host_id, session_id, cached)) = &self.attention_cache {
            if *revision == self.revision
                && host_id == &open.host_id
                && session_id == &open.session_id
            {
                return cached.clone();
            }
        }
        #[cfg(test)]
        {
            self.attention_visits += self.inventory.len();
        }
        let result =
            crate::app_state::policy::select_next_attention_session(open, self.inventory_rows());
        self.attention_cache = Some((
            self.revision,
            open.host_id.clone(),
            open.session_id.clone(),
            result.clone(),
        ));
        result
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn snapshot(&self) -> SessionListSnapshot {
        let mut rows: Vec<SessionRow> = self
            .rows
            .iter()
            .filter(|row| {
                row.matches_filters(
                    self.agent_filter.as_deref(),
                    self.cwd_filter.as_deref(),
                    &self.query,
                    self.shows_archived,
                )
            })
            .cloned()
            .collect();
        sort_session_rows(&mut rows);
        let mut agents = self.agents.clone();
        for agent in &mut agents {
            agent.needs_confirmation_count = self
                .inventory
                .values()
                .filter(|row| {
                    (!row.archived || self.shows_archived)
                        && row.instance_id == agent.agent_id
                        && row.status == SessionStatus::NeedsConfirmation
                })
                .count() as u32;
        }
        let empty_reason = self.empty_reason(rows.len());
        let suggested_cwd = suggested_create_cwd(&self.workspaces);
        // With no recent workspace there is no suggestion to fall back to, so a
        // fresh Host keeps the Agent default instead of inventing a directory.
        let suggested_seed = (!self.workspaces.is_empty()).then_some(suggested_cwd.as_str());
        let create_seed = resolve_create_seed(
            self.create_preference
                .as_ref()
                .map(|(agent_id, cwd)| (agent_id.as_str(), cwd.as_str())),
            &agents,
            suggested_seed,
        );
        let is_multi_agent = agents
            .iter()
            .filter(|agent| {
                agent.availability != crate::app_state::snapshot::AgentAvailability::Disabled
            })
            .count()
            > 1;
        SessionListSnapshot {
            revision: self.revision,
            host_id: self.host_id.clone(),
            display_state: self.display_state,
            error: self.error.clone(),
            rows,
            workspaces: self.workspaces.clone(),
            is_multi_agent,
            agent_chips: project_agent_chips(&agents, self.agent_filter.as_deref(), is_multi_agent),
            project_sections: project_project_sections(
                &self.workspaces,
                &agents,
                is_multi_agent,
                self.agent_filter.as_deref(),
            ),
            recent_workspaces: project_recent_workspaces(&self.workspaces, &agents),
            connection_presentation: self.connection_presentation.clone(),
            agents,
            agent_filter: self.agent_filter.clone(),
            cwd_filter: self.cwd_filter.clone(),
            showing_cached: self.showing_cached,
            complete: self.complete,
            has_more: self.has_more,
            loading_more: self.loading_more,
            query: self.query.clone(),
            shows_archived: self.shows_archived,
            archived_count: self.archived_count,
            empty_reason,
            suggested_create_cwd: suggested_cwd,
            create_agent_id: create_seed.agent_id,
            create_cwd: create_seed.cwd,
            create_cwd_explicit_default: create_seed.explicit_default,
        }
    }

    /// Refresh the connection badge from the selected Host's current monitor
    /// state.
    ///
    /// The badge joins the shell store's Host connection state with this list's
    /// inventory state, so Core reconciles it once per transition instead of
    /// letting each shell recompute the join. A revision bump only happens when
    /// the projected badge actually changes.
    pub(crate) fn reconcile_host_connection(&mut self, host: Option<&HostRow>) {
        let next = session_connection_presentation(
            host,
            self.showing_cached,
            self.display_state,
            self.error.is_some(),
            &self.agents,
        );
        let next_fingerprint = host
            .filter(|row| row.host_id == self.host_id)
            .map(|row| row.fingerprint.clone())
            .unwrap_or_default();
        let next_label = host
            .filter(|row| row.host_id == self.host_id)
            .map(|row| {
                let trimmed = row.display_name.trim();
                if trimmed.is_empty() {
                    row.host_id.clone()
                } else {
                    row.display_name.clone()
                }
            })
            .unwrap_or_else(|| self.host_id.clone());
        let host_identity_changed =
            self.host_fingerprint != next_fingerprint || self.host_label != next_label;
        if host_identity_changed {
            self.host_fingerprint = next_fingerprint;
            self.host_label = next_label;
            for row in &mut self.rows {
                stamp_host_routing(row, &self.host_fingerprint, &self.host_label);
            }
            for row in self.inventory.values_mut() {
                stamp_host_routing(row, &self.host_fingerprint, &self.host_label);
            }
        }
        let rows_changed =
            host_identity_changed && (!self.rows.is_empty() || !self.inventory.is_empty());
        if next != self.connection_presentation || rows_changed {
            self.connection_presentation = next;
            self.bump();
        }
    }

    /// Explain a completed page with no visible rows. Loading and failed states
    /// own their own copy, so they never carry an empty reason.
    fn empty_reason(&self, visible_rows: usize) -> Option<SessionListEmptyReason> {
        match self.display_state {
            SessionListDisplayState::Loading | SessionListDisplayState::Failed => None,
            SessionListDisplayState::Content | SessionListDisplayState::Empty => {
                if self.no_enabled_agents && visible_rows == 0 {
                    return Some(SessionListEmptyReason::NoEnabledAgents);
                }
                session_list_empty_reason(
                    self.complete,
                    visible_rows,
                    self.has_active_filter(),
                    self.shows_archived,
                    self.archived_count,
                )
            }
        }
    }

    /// Whether a search query or an Agent/workspace filter narrows the list.
    fn has_active_filter(&self) -> bool {
        self.agent_filter.is_some() || self.cwd_filter.is_some() || !self.query.trim().is_empty()
    }

    /// Resolve one row from the Host-scoped inventory regardless of the
    /// switcher's current search or archived visibility filters.
    pub(crate) fn row(&self, host_id: &str, session_id: &str) -> Option<&SessionRow> {
        self.inventory
            .get(session_id)
            .filter(|row| row.host_id == host_id)
    }

    /// Iterate every row this store has observed for the active Host,
    /// independent of the current search, Agent/workspace and archived
    /// filters and of the loaded page window.
    pub(crate) fn inventory_rows(&self) -> impl Iterator<Item = &SessionRow> + '_ {
        self.inventory.values()
    }

    /// Resolve one row exactly as the session switcher currently shows it.
    ///
    /// Applies the same Agent/workspace/query/archive filters as
    /// [`Self::snapshot`], so a page projection that mirrors a visible row never
    /// disagrees with the row the user opened.
    pub(crate) fn visible_row(&self, host_id: &str, session_id: &str) -> Option<&SessionRow> {
        self.rows.iter().find(|row| {
            row.host_id == host_id
                && row.session_id == session_id
                && row.matches_filters(
                    self.agent_filter.as_deref(),
                    self.cwd_filter.as_deref(),
                    &self.query,
                    self.shows_archived,
                )
        })
    }

    /// Whether the loaded list describes a Multi-Agent Host.
    pub(crate) fn is_multi_agent(&self) -> bool {
        self.agents
            .iter()
            .filter(|agent| {
                agent.availability != crate::app_state::snapshot::AgentAvailability::Disabled
            })
            .count()
            > 1
    }

    pub(crate) fn host_id(&self) -> &str {
        &self.host_id
    }

    /// Project the Host's remembered create-sheet choice.
    ///
    /// A preference only applies while the list is scoped to its Host, so a
    /// late read from a Host switch can never seed the next Host's sheet.
    /// `None` clears any remembered choice when the cache authoritatively has
    /// no row; callers skip this call when the read itself failed.
    pub(crate) fn apply_create_preference(
        &mut self,
        host_id: &str,
        preference: Option<(&str, &str)>,
    ) {
        if self.host_id != host_id {
            return;
        }
        let next = preference.map(|(agent_id, cwd)| (agent_id.to_owned(), cwd.to_owned()));
        if self.create_preference != next {
            self.create_preference = next;
            self.bump();
        }
    }

    /// Whether the active list is degraded (failed, showing cached rows, or
    /// carrying a refresh error) and should reconcile once connectivity recovers.
    pub(crate) fn needs_reconcile(&self) -> bool {
        self.display_state == SessionListDisplayState::Failed
            || self.showing_cached
            || self.error.is_some()
    }

    /// One Agent summary by id, if the catalog projected it.
    pub(crate) fn agent(&self, agent_id: &str) -> Option<&SessionListAgentSummary> {
        self.agents.iter().find(|agent| agent.agent_id == agent_id)
    }

    /// Resolve the Agent a create/fork should attribute a new row to.
    pub(crate) fn resolve_agent_id(&self, preferred: Option<&str>) -> Option<String> {
        if let Some(preferred) = preferred {
            // A preferred id not present in the catalog can come from an
            // offline create/fork receipt and stays usable. A present row
            // marked Disabled is metadata only and cannot be targeted.
            if self
                .agents
                .iter()
                .find(|agent| agent.agent_id == preferred)
                .is_none_or(agent_is_enabled)
            {
                return Some(preferred.to_owned());
            }
        }
        if let Some(filtered) = self.agent_filter.as_deref() {
            if self
                .agents
                .iter()
                .any(|agent| agent.agent_id == filtered && agent_is_enabled(agent))
            {
                return Some(filtered.to_owned());
            }
        }
        let mut enabled = self.agents.iter().filter(|agent| agent_is_enabled(agent));
        match (enabled.next(), enabled.next()) {
            (Some(only), None) => Some(only.agent_id.clone()),
            _ => None,
        }
    }

    /// Build a page request for the store's current cursor and filters.
    pub(crate) fn page_request(&self, host_id: &str) -> SessionListRequest {
        SessionListRequest {
            host_id: host_id.to_owned(),
            instance_id: self.agent_filter.clone(),
            cursor: self.cursor.clone(),
            limit: crate::app_state::stores::SESSION_PAGE_LIMIT,
            query: self.query.clone(),
            include_archived: self.shows_archived,
            cwd: self.cwd_filter.clone(),
        }
    }

    pub(crate) fn begin_load(&mut self, host_id: &str) -> OpToken {
        let token = self.load.begin();
        self.more.invalidate();
        self.loading_more = false;
        // A page started now is requested after every local row already
        // inserted; only mutations landing while it is in flight are stale
        // with respect to its response.
        self.load_local_row_epoch = self.local_row_epoch;
        self.local_rows_since_load.clear();
        // A reload always starts at page 1; the previous cursor cannot be
        // resumed once a newer page-one request is in flight.
        self.cursor = None;
        self.has_more = false;
        if self.host_id != host_id {
            self.rows.clear();
            self.inventory.clear();
            self.seen_at.clear();
            self.error = None;
            self.showing_cached = false;
            self.complete = false;
            self.no_enabled_agents = false;
            self.cursor = None;
            self.has_more = false;
            self.workspaces.clear();
            self.host_workspaces.clear();
            self.agents.clear();
            self.archived_count = 0;
            self.create_preference = None;
            // Agent ids are Host-scoped; project and search filters are not.
            self.agent_filter = None;
            self.cwd_filter = None;
            self.connection_presentation = SessionConnectionPresentation::default();
            self.host_id = host_id.to_owned();
            self.host_fingerprint.clear();
            self.host_label = host_id.to_owned();
        }
        self.display_state = if self.rows.is_empty() {
            SessionListDisplayState::Loading
        } else {
            SessionListDisplayState::Content
        };
        self.error = None;
        self.bump();
        token
    }

    /// Project cached SQLite rows before the network page arrives.
    pub(crate) fn apply_cached(
        &mut self,
        token: OpToken,
        host_id: &str,
        cached: &[crate::api::SessionSummary],
        persisted_seen: &HashMap<String, i64>,
        agents: &[SessionListAgentSummary],
    ) {
        if !self.load.accepts(token) || self.host_id != host_id {
            return;
        }
        // Background reconciles (such as HostCatalogChanged) reload the same
        // Host while live rows are already displayed; never regress visible
        // rows or flip `showing_cached` back to true, while still indexing any
        // hidden/archived cached entries into `inventory` for deep-link title
        // resolution.
        if !self.rows.is_empty() && !self.showing_cached {
            self.absorb_seen(persisted_seen);
            let inventory_before = self.inventory.len();
            for summary in cached {
                self.inventory
                    .entry(summary.session_id.clone())
                    .or_insert_with(|| {
                        let seen_at = *self
                            .seen_at
                            .entry(summary.session_id.clone())
                            .or_insert(summary.updated_at_unix_ms);
                        let mut row = SessionRow::from_summary(host_id, summary, seen_at);
                        stamp_host_routing(&mut row, &self.host_fingerprint, &self.host_label);
                        row
                    });
            }
            // Inventory-only cached rows (hidden/archived entries) are part of
            // next-attention and failed-send projections even though visible
            // rows stay unchanged. Bump only when the inventory actually grew,
            // so repeating the same cached overlay keeps the PERF-004 caches
            // warm while a fresh hidden NeedsConfirmation/failed row invalidates
            // attention, failed-send and display caches immediately.
            if self.inventory.len() != inventory_before {
                self.bump();
            }
            return;
        }
        self.absorb_seen(persisted_seen);
        if !agents.is_empty() {
            self.agents = agents.to_vec();
        }
        let mut rows: Vec<SessionRow> = cached
            .iter()
            .map(|summary| {
                let seen_at = *self
                    .seen_at
                    .entry(summary.session_id.clone())
                    .or_insert(summary.updated_at_unix_ms);
                SessionRow::from_summary(host_id, summary, seen_at)
            })
            .collect();
        if self.load_local_row_epoch != self.local_row_epoch {
            // A cached read started before a local insert is stale for that
            // row; keep the freshly created/forked row visible over the cache.
            for write in &self.local_rows_since_load {
                let local = &write.row;
                if let Some(existing) = rows.iter_mut().find(|current| {
                    current.host_id == local.host_id && current.session_id == local.session_id
                }) {
                    *existing = local.clone();
                } else {
                    rows.push(local.clone());
                }
            }
        }
        decorate_rows(
            &mut rows,
            &self.agents,
            &self.host_fingerprint,
            &self.host_label,
        );
        self.inventory = rows
            .iter()
            .cloned()
            .map(|row| (row.session_id.clone(), row))
            .collect();
        self.rows = rows;
        self.showing_cached = !self.rows.is_empty();
        self.complete = false;
        self.cursor = None;
        self.has_more = false;
        self.loading_more = false;
        self.error = None;
        self.recompute_local_summaries();
        if !self.rows.is_empty() {
            self.display_state = SessionListDisplayState::Content;
        }
        self.bump();
    }

    /// Apply one page response. `append` is true for a load-more page.
    pub(crate) fn apply_page(
        &mut self,
        token: OpToken,
        host_id: &str,
        list: &SessionList,
        persisted_seen: &HashMap<String, i64>,
        agents: &[SessionListAgentSummary],
        append: bool,
    ) {
        if append {
            if !self.more.accepts(token) || self.host_id != host_id {
                return;
            }
        } else if !self.load.accepts(token) || self.host_id != host_id {
            return;
        }
        self.absorb_seen(persisted_seen);
        let host_baseline = self.seen_at.values().copied().max().unwrap_or(0);
        // Capture filter state BEFORE `reconcile_agent_filter()` can clear a
        // newly-disabled agent filter: this page was fetched under the prior
        // filter and must not overwrite the full Host workspace catalog.
        let page_was_unfiltered = self.agent_filter.is_none()
            && self.cwd_filter.is_none()
            && self.query.trim().is_empty();
        let page_had_query = !self.query.trim().is_empty();
        if !agents.is_empty() {
            self.agents = agents.to_vec();
            self.reconcile_agent_filter();
        }
        let incoming: Vec<SessionRow> = list
            .sessions
            .iter()
            .map(|summary| {
                // First time this store sees a Host without a persisted
                // watermark, baseline every row to `updated_at_unix_ms` so cold
                // start does not flood historical sessions as unread. Once a
                // Host baseline exists, a brand-new session newer than that
                // baseline (created on desktop) starts unread at the baseline,
                // while older paginated rows stay baselined to their own timestamp.
                let seen_at = *self
                    .seen_at
                    .entry(summary.session_id.clone())
                    .or_insert_with(|| {
                        if host_baseline > 0 && summary.updated_at_unix_ms > host_baseline {
                            host_baseline
                        } else {
                            summary.updated_at_unix_ms
                        }
                    });
                SessionRow::from_summary(host_id, summary, seen_at)
            })
            .collect();
        // Rows created/forked locally while this page was in flight are newer
        // than the Host snapshot that produced it. Overlay them over the page
        // so a stale response cannot make a confirmed create/fork disappear.
        let stale_locals: Vec<LocalRowWrite> =
            if self.load_local_row_epoch != self.local_row_epoch && self.host_id == host_id {
                self.local_rows_since_load.clone()
            } else {
                Vec::new()
            };
        // A page's workspace catalog already counts every local row whose
        // contribution it reflects: rows it lists itself, rows settled by an
        // earlier accepted page, and (for a load-more response, which
        // summarises the whole filtered inventory) every row confirmed before
        // the append began. Only writes with a still-pending contribution are
        // folded, so a later append catalog never adds the same row twice.
        let foldable_locals: Vec<SessionRow> = stale_locals
            .iter()
            .filter(|local| local.pending_fold)
            .map(|local| local.row.clone())
            .collect();
        let incoming_local_keys: HashMap<String, (String, String)> = if foldable_locals.is_empty() {
            HashMap::new()
        } else {
            incoming
                .iter()
                .filter_map(|row| local_workspace_key(row).map(|key| (row.session_id.clone(), key)))
                .collect()
        };
        let incoming_session_ids: std::collections::HashSet<String> = if stale_locals.is_empty() {
            std::collections::HashSet::new()
        } else {
            incoming.iter().map(|row| row.session_id.clone()).collect()
        };
        if append {
            for row in incoming {
                if let Some(existing) = self.rows.iter_mut().find(|current| {
                    current.host_id == row.host_id && current.session_id == row.session_id
                }) {
                    *existing = row;
                } else {
                    self.rows.push(row);
                }
            }
        } else {
            self.rows = incoming;
        }
        for write in &stale_locals {
            let local = &write.row;
            if let Some(existing) = self.rows.iter_mut().find(|current| {
                current.host_id == local.host_id && current.session_id == local.session_id
            }) {
                *existing = local.clone();
            } else {
                self.rows.push(local.clone());
            }
        }
        decorate_rows(
            &mut self.rows,
            &self.agents,
            &self.host_fingerprint,
            &self.host_label,
        );
        let window = self.rows.clone();
        self.remember_rows(&window);
        let incoming_workspaces: Vec<WorkspaceSummaryView> = list
            .workspaces
            .iter()
            .map(|workspace| WorkspaceSummaryView {
                cwd: workspace.cwd.clone(),
                name: workspace.name.clone(),
                instance_id: workspace.instance_id.clone(),
                session_count: workspace.session_count,
                active_count: workspace.active_count,
                latest_updated_at_unix_ms: workspace.latest_updated_at_unix_ms,
            })
            .collect();
        if page_was_unfiltered {
            self.host_workspaces = incoming_workspaces.clone();
            self.workspaces = incoming_workspaces;
        } else {
            // Search responses report query-hit counts, not full workspace
            // totals; never overwrite `host_workspaces` counts from a query.
            if !page_had_query {
                self.merge_new_host_workspaces(&incoming_workspaces);
            }
            self.workspaces = if self.host_workspaces.is_empty() {
                incoming_workspaces
            } else {
                self.filtered_host_workspaces()
            };
        }
        if !foldable_locals.is_empty() {
            self.fold_local_rows_into_workspaces(&foldable_locals, &incoming_local_keys);
        }
        if !stale_locals.is_empty() {
            // Rows listed by the accepted page are confirmed in the Host's
            // snapshot and catalog; later pages include them, so they need no
            // further overlay or fold. Retained rows stay only as a fresher
            // overlay for stale pages, and the catalog just installed (plus any
            // fold above) now accounts for their contribution.
            self.local_rows_since_load
                .retain(|local| !incoming_session_ids.contains(&local.row.session_id));
            for local in &mut self.local_rows_since_load {
                local.pending_fold = false;
            }
        }
        self.archived_count = list.archived_count;
        self.cursor = list.next_cursor.clone();
        self.has_more = self.cursor.is_some();
        self.complete = list.complete;
        self.no_enabled_agents = false;
        self.showing_cached = matches!(list.source.as_str(), "cache" | "mixed");
        self.loading_more = false;
        self.error = None;
        self.display_state = if self.rows.is_empty() {
            if list.complete {
                SessionListDisplayState::Empty
            } else {
                SessionListDisplayState::Content
            }
        } else {
            SessionListDisplayState::Content
        };
        self.data_generation += 1;
        self.bump();
    }

    /// Drop every identity-scoped row and fence in-flight loads so a result
    /// from the previous account cannot populate the next account's list.
    pub(crate) fn reset_identity(&mut self) {
        self.load.invalidate();
        self.more.invalidate();
        self.host_id.clear();
        self.host_fingerprint.clear();
        self.host_label.clear();
        self.display_state = SessionListDisplayState::Loading;
        self.error = None;
        self.rows.clear();
        self.inventory.clear();
        self.seen_at.clear();
        self.workspaces.clear();
        self.host_workspaces.clear();
        self.agents.clear();
        self.agent_filter = None;
        self.cwd_filter = None;
        self.showing_cached = false;
        self.complete = false;
        self.no_enabled_agents = false;
        self.cursor = None;
        self.has_more = false;
        self.loading_more = false;
        self.archived_count = 0;
        self.create_preference = None;
        self.local_row_epoch = 0;
        self.load_local_row_epoch = 0;
        self.local_rows_since_load.clear();
        self.connection_presentation = SessionConnectionPresentation::default();
        self.bump();
    }

    /// Clear projections for Hosts that were removed by a Cloud account change,
    /// keeping locally paired Hosts' session lists and load fences intact.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) {
        if removed_hosts.is_empty() {
            return;
        }
        if !self.host_id.is_empty() && removed_hosts.iter().any(|host| host == &self.host_id) {
            self.reset_identity();
            return;
        }
        let before = self.rows.len();
        self.rows
            .retain(|row| !removed_hosts.iter().any(|host| host == &row.host_id));
        self.inventory
            .retain(|_, row| !removed_hosts.iter().any(|host| host == &row.host_id));
        if self.rows.len() != before {
            self.bump();
        }
    }

    /// Advance the seen watermark for one session on the active Host and clear
    /// `Unread` immediately when the watermark catches up.
    pub(crate) fn mark_seen(&mut self, host_id: &str, session_id: &str, seen_at_unix_ms: i64) {
        if self.host_id != host_id || seen_at_unix_ms <= 0 {
            return;
        }
        let entry = self.seen_at.entry(session_id.to_owned()).or_insert(0);
        if seen_at_unix_ms <= *entry {
            return;
        }
        *entry = seen_at_unix_ms;
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.host_id == host_id && row.session_id == session_id)
        {
            if row.status == SessionStatus::Unread && seen_at_unix_ms >= row.updated_at_unix_ms {
                row.status = SessionStatus::Idle;
                self.bump();
            }
        }
        if let Some(row) = self.inventory.get_mut(session_id) {
            if row.status == SessionStatus::Unread && seen_at_unix_ms >= row.updated_at_unix_ms {
                row.status = SessionStatus::Idle;
            }
        }
    }

    /// Synchronize one open session's live status into the cached list row so
    /// the list never contradicts the active conversation view.
    pub(crate) fn sync_live_status(
        &mut self,
        host_id: &str,
        session_id: &str,
        needs_confirmation: bool,
        running: bool,
        queued_prompts: Option<u32>,
    ) {
        if self.host_id != host_id {
            return;
        }
        let seen_at = self.seen_at.get(session_id).copied().unwrap_or(0);
        let changed = self
            .rows
            .iter()
            .position(|row| row.host_id == host_id && row.session_id == session_id)
            .map(|index| {
                let row = &mut self.rows[index];
                // A conversation without a loaded QueueView cannot certify that
                // the Host's queued-prompt count is zero; keep the last known
                // count until the queue is actually read.
                let queued_prompts = queued_prompts.unwrap_or(row.queued_prompts);
                let next_status = session_status(
                    needs_confirmation,
                    running,
                    queued_prompts,
                    row.updated_at_unix_ms,
                    seen_at,
                );
                let next_pinned = next_status.is_pinned();
                let changed = row.running != running
                    || row.queued_prompts != queued_prompts
                    || row.status != next_status
                    || row.pinned != next_pinned;
                if changed {
                    row.running = running;
                    row.queued_prompts = queued_prompts;
                    row.status = next_status;
                    // `pinned` is a projection of the status; a live status
                    // transition must keep the row in the section its badge
                    // names, and Core's active-first ordering reads this flag.
                    row.pinned = next_pinned;
                }
                let updated = row.clone();
                if let Some(inventory) = self.inventory.get_mut(session_id) {
                    inventory.running = updated.running;
                    inventory.queued_prompts = updated.queued_prompts;
                    inventory.status = updated.status;
                    inventory.pinned = updated.pinned;
                }
                changed
            })
            .unwrap_or(false);
        if changed {
            self.data_generation += 1;
            self.bump();
        }
    }

    /// Project the durable outbox's failed/uncertain send indicator onto the
    /// active Host's session rows so users see unsent failures from the list.
    pub(crate) fn sync_failed_sends(
        &mut self,
        failed_session_ids: &std::collections::HashSet<&str>,
    ) {
        let next_ids: std::collections::HashSet<String> = failed_session_ids
            .iter()
            .map(|id| (*id).to_owned())
            .collect();
        if let Some((applied_ids, revision)) = &self.failed_sends_applied {
            if *revision == self.revision && *applied_ids == next_ids {
                return;
            }
        }
        #[cfg(test)]
        {
            self.failed_sends_visits += self.rows.len() + self.inventory.len();
        }
        let mut changed = false;
        for row in &mut self.rows {
            let next = failed_session_ids.contains(row.session_id.as_str());
            if row.has_failed_send != next {
                row.has_failed_send = next;
                changed = true;
            }
        }
        for (session_id, row) in &mut self.inventory {
            let next = failed_session_ids.contains(session_id.as_str());
            if row.has_failed_send != next {
                row.has_failed_send = next;
                changed = true;
            }
        }
        if changed {
            self.bump();
        }
        self.failed_sends_applied = Some((next_ids, self.revision));
    }

    /// Update the Host's projected Agent catalog even when session paging fails
    /// so the header Agents status pill stays aligned with the Hub.
    pub(crate) fn apply_agents(
        &mut self,
        token: OpToken,
        host_id: &str,
        agents: &[SessionListAgentSummary],
    ) {
        if !self.load.accepts(token) || self.host_id != host_id {
            return;
        }
        let catalog_changed = self.agents != agents;
        self.agents = agents.to_vec();
        let filter_changed = self.reconcile_agent_filter();
        if catalog_changed || filter_changed {
            self.bump();
        }
    }

    /// Reconcile the Host Agent catalog after the page it accompanies has
    /// already been committed.
    ///
    /// The read is fenced by the exact page operation that issued it: a late
    /// reply is ignored once a newer page, filter reload, Host switch or
    /// identity reset superseded that operation, so background reconciliation
    /// can never roll a newer list back. Rows already committed for the
    /// accepted page are re-decorated in place with the reconciled Agent
    /// names/origins, and the page's cursor fields survive an Agent-filter
    /// reset exactly as they did when the catalog arrived together with
    /// [`Self::apply_page`].
    pub(crate) fn apply_agents_after_page(
        &mut self,
        host_id: &str,
        token: OpToken,
        append: bool,
        agents: &[SessionListAgentSummary],
    ) -> bool {
        if self.host_id != host_id || agents.is_empty() {
            return false;
        }
        let fence_current = if append {
            self.more.accepts(token)
        } else {
            self.load.accepts(token)
        };
        if !fence_current {
            return false;
        }
        let catalog_changed = self.agents != agents;
        self.agents = agents.to_vec();
        // `apply_page` used to reconcile the Agent filter before it assigned
        // the page's cursor fields. Preserve the just-committed page fields
        // when a newly-disabled filtered Agent is cleared here.
        let page_cursor = self.cursor.clone();
        let page_has_more = self.has_more;
        let page_complete = self.complete;
        let page_loading_more = self.loading_more;
        let filter_changed = self.reconcile_agent_filter();
        if filter_changed {
            self.cursor = page_cursor;
            self.has_more = page_has_more;
            self.complete = page_complete;
            self.loading_more = page_loading_more;
        }
        let before: Vec<(Option<String>, Option<String>)> = self
            .rows
            .iter()
            .map(|row| (row.agent_name.clone(), row.agent_origin.clone()))
            .collect();
        decorate_rows(
            &mut self.rows,
            &self.agents,
            &self.host_fingerprint,
            &self.host_label,
        );
        let rows_changed =
            self.rows.iter().zip(&before).any(|(row, (name, origin))| {
                row.agent_name != *name || row.agent_origin != *origin
            });
        if rows_changed {
            let window = self.rows.clone();
            self.remember_rows(&window);
        }
        if catalog_changed || filter_changed || rows_changed {
            self.bump();
            return true;
        }
        false
    }

    /// Record an authoritative empty state when the Hub is reachable but has no
    /// enabled Agents (`list_sessions` returned `InstanceUnavailable` with no
    /// Agent filter and `list_sources` reported zero enabled Agents).
    pub(crate) fn apply_no_enabled_agents(
        &mut self,
        token: OpToken,
        host_id: &str,
        agents: &[SessionListAgentSummary],
    ) {
        if !self.load.accepts(token) || self.host_id != host_id {
            return;
        }
        self.agents = agents.to_vec();
        self.reconcile_agent_filter();
        self.rows.clear();
        self.workspaces.clear();
        self.host_workspaces.clear();
        self.archived_count = 0;
        self.cursor = None;
        self.has_more = false;
        self.complete = true;
        self.no_enabled_agents = true;
        self.showing_cached = false;
        self.loading_more = false;
        self.error = None;
        self.display_state = SessionListDisplayState::Empty;
        self.data_generation += 1;
        self.bump();
    }

    pub(crate) fn fail(&mut self, token: OpToken, error: AppError) {
        if !self.load.accepts(token) {
            return;
        }
        self.no_enabled_agents = false;
        self.loading_more = false;
        self.error = Some(error);
        self.display_state = if self.rows.is_empty() {
            SessionListDisplayState::Failed
        } else {
            SessionListDisplayState::Content
        };
        self.bump();
    }

    /// Begin one load-more page when a cursor exists.
    pub(crate) fn begin_load_more(&mut self, host_id: &str) -> Option<OpToken> {
        if self.host_id != host_id || !self.has_more || self.loading_more {
            return None;
        }
        let token = self.more.begin();
        self.loading_more = true;
        // A load-more response's workspace catalog summarises the whole
        // filtered inventory, so it already counts every local row confirmed
        // before this append began. Only writes that land while the append is
        // in flight can be missing from that catalog and need folding.
        for local in &mut self.local_rows_since_load {
            local.pending_fold = false;
        }
        self.bump();
        Some(token)
    }

    /// True while `token` still owns the active load-more operation.
    ///
    /// A reload, filter change, identity reset or completed/failed page
    /// supersedes an earlier request, whose late failure must not reset the
    /// current window.
    pub(crate) fn load_more_is_current(&self, token: OpToken) -> bool {
        self.loading_more && self.more.accepts(token)
    }

    /// True when `token` still owns the page slot that was just applied, so a
    /// caller may project side effects (for example resolving the durable
    /// outbox's accepted running hold) only for an accepted page.
    pub(crate) fn page_is_current(&self, host_id: &str, token: OpToken, append: bool) -> bool {
        if self.host_id != host_id {
            return false;
        }
        if append {
            self.more.accepts(token)
        } else {
            self.load.accepts(token)
        }
    }

    /// Invalidate the page cursor after `SnapshotRequired` so the controller
    /// can transparently reload page 1.
    pub(crate) fn reset_cursor(&mut self) {
        self.reset_page();
        self.bump();
    }

    pub(crate) fn fail_load_more(&mut self, token: OpToken, error: AppError) {
        if !self.more.accepts(token) {
            return;
        }
        self.loading_more = false;
        self.error = Some(error);
        self.display_state = SessionListDisplayState::Content;
        self.bump();
    }

    /// Set the search filter. Returns true when it actually changed.
    pub(crate) fn set_query(&mut self, query: &str) -> bool {
        if self.query == query {
            return false;
        }
        self.query = query.to_owned();
        self.reset_page();
        self.recompute_local_summaries();
        self.bump();
        true
    }

    /// Set the archived visibility filter. Returns true when it changed.
    pub(crate) fn set_shows_archived(&mut self, shows: bool) -> bool {
        if self.shows_archived == shows {
            return false;
        }
        self.shows_archived = shows;
        self.reset_page();
        self.bump();
        true
    }

    /// Set the Agent filter. Returns true when it changed.
    pub(crate) fn set_agent_filter(&mut self, agent_id: Option<&str>) -> bool {
        let agent_id = agent_id.map(str::to_owned);
        if self.agent_filter == agent_id {
            return false;
        }
        self.agent_filter = agent_id;
        // Drop a workspace filter that does not belong to the newly selected
        // Agent so the list never lands in an invisible empty scope.
        if let Some(cwd) = self.cwd_filter.as_deref() {
            if !self.host_workspaces.is_empty()
                && !self.filtered_host_workspaces().iter().any(|w| w.cwd == cwd)
            {
                self.cwd_filter = None;
            }
        }
        self.reset_page();
        self.recompute_local_summaries();
        self.bump();
        true
    }

    /// Set the exact workspace filter. Returns true when it changed.
    pub(crate) fn set_cwd_filter(&mut self, cwd: Option<&str>) -> bool {
        let cwd = cwd.map(str::to_owned);
        if self.cwd_filter == cwd {
            return false;
        }
        self.cwd_filter = cwd;
        self.reset_page();
        self.recompute_local_summaries();
        self.bump();
        true
    }

    /// Insert a Session created on this Host without waiting for a refresh.
    pub(crate) fn insert_created(
        &mut self,
        host_id: &str,
        summary: &crate::api::SessionSummary,
        agent: Option<&SessionListAgentSummary>,
    ) {
        if self.host_id != host_id {
            return;
        }
        if let Some(agent) = agent {
            if !self
                .agents
                .iter()
                .any(|known| known.agent_id == agent.agent_id)
            {
                self.agents.push(agent.clone());
            }
        }
        let seen_at = summary.updated_at_unix_ms;
        self.seen_at.insert(summary.session_id.clone(), seen_at);
        let mut row = SessionRow::from_summary(host_id, summary, seen_at);
        decorate_rows(
            std::slice::from_mut(&mut row),
            &self.agents,
            &self.host_fingerprint,
            &self.host_label,
        );
        if let Some(existing) = self
            .rows
            .iter()
            .find(|current| current.session_id == row.session_id)
        {
            // A details read does not carry the Agent catalog; keep the
            // metadata already resolved for this row.
            if row.agent_name.is_none() {
                row.agent_name = existing.agent_name.clone();
                row.agent_origin = existing.agent_origin.clone();
            }
        }
        let previous = self
            .inventory
            .get(&summary.session_id)
            .cloned()
            .or_else(|| {
                self.rows
                    .iter()
                    .find(|current| current.session_id == summary.session_id)
                    .cloned()
            });
        let local_row = row.clone();
        if let Some(existing) = self
            .rows
            .iter_mut()
            .find(|current| current.session_id == row.session_id)
        {
            *existing = row;
        } else {
            self.rows.push(row);
        }
        let window = self.rows.clone();
        self.remember_rows(&window);
        if self.display_state != SessionListDisplayState::Content {
            self.display_state = SessionListDisplayState::Content;
        }
        self.note_local_row(previous.as_ref(), &local_row);
        self.bump();
    }

    /// Replace one row with a freshly read summary (for example a fork child).
    pub(crate) fn upsert_row(
        &mut self,
        host_id: &str,
        summary: &crate::api::SessionSummary,
        agents: &[SessionListAgentSummary],
    ) {
        if self.host_id != host_id {
            return;
        }
        if !agents.is_empty() {
            self.agents = agents.to_vec();
        }
        let seen_at = self
            .seen_at
            .get(&summary.session_id)
            .copied()
            .unwrap_or(summary.updated_at_unix_ms);
        let mut row = SessionRow::from_summary(host_id, summary, seen_at);
        decorate_rows(
            std::slice::from_mut(&mut row),
            &self.agents,
            &self.host_fingerprint,
            &self.host_label,
        );
        let previous = self
            .inventory
            .get(&summary.session_id)
            .cloned()
            .or_else(|| {
                self.rows
                    .iter()
                    .find(|current| current.session_id == summary.session_id)
                    .cloned()
            });
        let local_row = row.clone();
        if let Some(existing) = self
            .rows
            .iter_mut()
            .find(|current| current.session_id == row.session_id)
        {
            *existing = row;
        } else {
            self.rows.push(row);
        }
        let window = self.rows.clone();
        self.remember_rows(&window);
        self.note_local_row(previous.as_ref(), &local_row);
        self.data_generation += 1;
        self.bump();
    }

    /// Record one locally written row and fold its contribution into the local
    /// workspace summaries immediately.
    fn note_local_row(&mut self, previous: Option<&SessionRow>, row: &SessionRow) {
        self.local_row_epoch = self.local_row_epoch.wrapping_add(1);
        let previous_key = previous.and_then(local_workspace_key);
        let next_key = local_workspace_key(row);
        if let Some(existing) = self.local_rows_since_load.iter_mut().find(|local| {
            local.row.host_id == row.host_id && local.row.session_id == row.session_id
        }) {
            // An in-place update keeps a new row's pending fold, while moving
            // out of its counted workspace always needs a fresh delta.
            existing.pending_fold |= previous_key != next_key;
            existing.row = row.clone();
        } else {
            // A newly inserted row, or one moved out of the workspace an
            // accepted catalog counted it in, still needs folding. Replacing a
            // Host-known row in place is already counted by that catalog.
            self.local_rows_since_load.push(LocalRowWrite {
                row: row.clone(),
                pending_fold: previous.is_none() || previous_key != next_key,
            });
        }
        if previous_key == next_key {
            return;
        }
        if let Some((instance_id, cwd)) = previous_key {
            let active = previous.is_some_and(local_row_is_active);
            self.adjust_local_workspace(
                &instance_id,
                &cwd,
                -1,
                if active { -1 } else { 0 },
                previous.map_or(0, |row| row.updated_at_unix_ms),
                false,
            );
        }
        if let Some((instance_id, cwd)) = next_key {
            self.adjust_local_workspace(
                &instance_id,
                &cwd,
                1,
                if local_row_is_active(row) { 1 } else { 0 },
                row.updated_at_unix_ms,
                true,
            );
        }
    }

    /// Apply one workspace count delta to the authoritative Host catalog when
    /// loaded, otherwise to the locally projected summaries.
    fn adjust_local_workspace(
        &mut self,
        instance_id: &str,
        cwd: &str,
        session_delta: i32,
        active_delta: i32,
        latest_updated_at_unix_ms: i64,
        add_if_missing: bool,
    ) {
        if !self.host_workspaces.is_empty() {
            adjust_workspace_catalog(
                &mut self.host_workspaces,
                instance_id,
                cwd,
                session_delta,
                active_delta,
                latest_updated_at_unix_ms,
                add_if_missing,
            );
            self.workspaces = self.filtered_host_workspaces();
        } else {
            adjust_workspace_catalog(
                &mut self.workspaces,
                instance_id,
                cwd,
                session_delta,
                active_delta,
                latest_updated_at_unix_ms,
                add_if_missing,
            );
        }
    }

    /// Fold locally inserted rows into the workspace catalog of a page that
    /// was requested before those rows existed.
    ///
    /// `incoming_keys` maps the page's own session ids to their workspace key,
    /// so a row already present in the page adds only its count delta (or just
    /// refreshes recency when the workspace is unchanged).
    fn fold_local_rows_into_workspaces(
        &mut self,
        local_rows: &[SessionRow],
        incoming_keys: &HashMap<String, (String, String)>,
    ) {
        let mut adjustments: Vec<LocalWorkspaceAdjustment> = Vec::new();
        for row in local_rows {
            let Some(next_key) = local_workspace_key(row) else {
                continue;
            };
            match incoming_keys.get(&row.session_id) {
                Some(previous_key) if previous_key == &next_key => {
                    adjustments.push((next_key, 0, 0, row.updated_at_unix_ms, false));
                }
                Some(previous_key) => {
                    adjustments.push((previous_key.clone(), -1, 0, i64::MIN, false));
                    adjustments.push((
                        next_key,
                        1,
                        if local_row_is_active(row) { 1 } else { 0 },
                        row.updated_at_unix_ms,
                        true,
                    ));
                }
                None => {
                    adjustments.push((
                        next_key,
                        1,
                        if local_row_is_active(row) { 1 } else { 0 },
                        row.updated_at_unix_ms,
                        true,
                    ));
                }
            }
        }
        if adjustments.is_empty() {
            return;
        }
        let catalog_mode = !self.host_workspaces.is_empty();
        for ((instance_id, cwd), session_delta, active_delta, latest, add_if_missing) in adjustments
        {
            if catalog_mode {
                adjust_workspace_catalog(
                    &mut self.host_workspaces,
                    &instance_id,
                    &cwd,
                    session_delta,
                    active_delta,
                    latest,
                    add_if_missing,
                );
            } else {
                adjust_workspace_catalog(
                    &mut self.workspaces,
                    &instance_id,
                    &cwd,
                    session_delta,
                    active_delta,
                    latest,
                    add_if_missing,
                );
            }
        }
        if catalog_mode {
            self.workspaces = self.filtered_host_workspaces();
        }
    }

    fn absorb_seen(&mut self, persisted_seen: &HashMap<String, i64>) {
        for (session_id, &seen_at) in persisted_seen {
            if seen_at > 0 {
                let entry = self.seen_at.entry(session_id.clone()).or_insert(0);
                *entry = (*entry).max(seen_at);
            }
        }
    }

    fn reset_page(&mut self) {
        self.cursor = None;
        self.has_more = false;
        self.complete = false;
        self.loading_more = false;
        self.more.invalidate();
    }

    /// Drop an Agent filter whose Agent is present in the catalog as disabled.
    ///
    /// Disabled Agents disappear from the chip row, so retaining their id as
    /// an invisible filter would make every reload ask for an ineligible Agent
    /// with no user-visible way to clear it. An explicit filter naming an id
    /// absent from the catalog stays intact so callers still observe a
    /// filtered-empty projection.
    fn reconcile_agent_filter(&mut self) -> bool {
        let Some(selected) = self.agent_filter.as_deref() else {
            return false;
        };
        let disabled = self
            .agents
            .iter()
            .any(|agent| agent.agent_id == selected && !agent_is_enabled(agent));
        if !disabled {
            return false;
        }
        self.agent_filter = None;
        self.reset_page();
        self.recompute_local_summaries();
        true
    }

    fn remember_rows(&mut self, rows: &[SessionRow]) {
        for row in rows {
            self.inventory.insert(row.session_id.clone(), row.clone());
        }
    }

    /// Merge scoped non-query workspace summaries into `host_workspaces`,
    /// updating existing `(cwd, instance_id)` totals in place and re-sorting
    /// deterministically by recency, instance id, and cwd.
    fn merge_new_host_workspaces(&mut self, incoming: &[WorkspaceSummaryView]) {
        for workspace in incoming {
            if let Some(existing) = self.host_workspaces.iter_mut().find(|current| {
                current.cwd == workspace.cwd && current.instance_id == workspace.instance_id
            }) {
                *existing = workspace.clone();
            } else {
                self.host_workspaces.push(workspace.clone());
            }
        }
        self.host_workspaces.sort_by(|left, right| {
            right
                .latest_updated_at_unix_ms
                .cmp(&left.latest_updated_at_unix_ms)
                .then_with(|| left.instance_id.cmp(&right.instance_id))
                .then_with(|| left.cwd.cmp(&right.cwd))
        });
    }

    fn filtered_host_workspaces(&self) -> Vec<WorkspaceSummaryView> {
        self.host_workspaces
            .iter()
            .filter(|workspace| {
                self.agent_filter
                    .as_deref()
                    .is_none_or(|agent| workspace.instance_id == agent)
            })
            .cloned()
            .collect()
    }

    /// Local counts for the cache-first paint: the Host projection is not
    /// loaded yet, so summarize the same pre-archive filtered rows locally.
    /// When an authoritative Host workspace catalog is already loaded, keep it
    /// intact across `cwd_filter` and `query` transitions so the workspace rail
    /// never shrinks and pops back.
    fn recompute_local_summaries(&mut self) {
        let pre_archive: Vec<SessionRow> = self
            .rows
            .iter()
            .filter(|row| {
                self.agent_filter
                    .as_deref()
                    .is_none_or(|agent| row.instance_id == agent)
                    && self.cwd_filter.as_deref().is_none_or(|cwd| row.cwd == cwd)
            })
            .filter(|row| crate::api::matches_session_query(&row.title, &row.cwd, &self.query))
            .cloned()
            .collect();
        self.archived_count = pre_archive.iter().filter(|row| row.archived).count() as u32;
        if self.host_workspaces.is_empty() {
            self.workspaces = project_workspace_summaries(&pre_archive);
        } else {
            self.workspaces = self.filtered_host_workspaces();
        }
    }
}

/// The `(instance_id, cwd)` workspace bucket a row contributes to, if any.
fn local_workspace_key(row: &SessionRow) -> Option<(String, String)> {
    let cwd = row.cwd.trim();
    (!cwd.is_empty()).then(|| (row.instance_id.clone(), cwd.to_owned()))
}

/// One workspace delta folded from a preserved local row:
/// `((instance_id, cwd), session_delta, active_delta, latest, add_if_missing)`.
type LocalWorkspaceAdjustment = ((String, String), i32, i32, i64, bool);

/// One locally written row kept for stale-page overlay, plus whether its
/// workspace contribution still needs folding into an accepted page catalog.
#[derive(Clone)]
struct LocalRowWrite {
    row: SessionRow,
    pending_fold: bool,
}

/// Whether a row counts toward its workspace's active (pinned) total.
fn local_row_is_active(row: &SessionRow) -> bool {
    matches!(
        row.status,
        SessionStatus::NeedsConfirmation | SessionStatus::Running
    )
}

/// Apply one signed count delta to a workspace summary catalog.
///
/// Existing entries are adjusted saturating at zero and their recency
/// watermark only moves forward. A positive delta for an unknown workspace adds
/// a locally projected summary (when `add_if_missing`), keeping the same stable
/// order as `merge_new_host_workspaces`.
fn adjust_workspace_catalog(
    catalog: &mut Vec<WorkspaceSummaryView>,
    instance_id: &str,
    cwd: &str,
    session_delta: i32,
    active_delta: i32,
    latest_updated_at_unix_ms: i64,
    add_if_missing: bool,
) {
    if let Some(existing) = catalog
        .iter_mut()
        .find(|workspace| workspace.cwd == cwd && workspace.instance_id == instance_id)
    {
        existing.session_count = (existing.session_count as i32 + session_delta).max(0) as u32;
        existing.active_count = (existing.active_count as i32 + active_delta).max(0) as u32;
        if latest_updated_at_unix_ms > existing.latest_updated_at_unix_ms {
            existing.latest_updated_at_unix_ms = latest_updated_at_unix_ms;
        }
        return;
    }
    if add_if_missing && session_delta > 0 {
        catalog.push(WorkspaceSummaryView {
            cwd: cwd.to_owned(),
            name: crate::app_state::policy::display_name(cwd),
            instance_id: instance_id.to_owned(),
            session_count: session_delta as u32,
            active_count: active_delta.max(0) as u32,
            latest_updated_at_unix_ms,
        });
        catalog.sort_by(|left, right| {
            right
                .latest_updated_at_unix_ms
                .cmp(&left.latest_updated_at_unix_ms)
                .then_with(|| left.instance_id.cmp(&right.instance_id))
                .then_with(|| left.cwd.cmp(&right.cwd))
        });
    }
}

/// Project the Host source catalog into Agent status summaries.
///
/// `SourceAvailability::Stale` is normalized to `Online` because directory
/// backfill completeness is independent of Agent reachability. Agents are
/// ordered Online → Unavailable → Offline → Disabled, then by name.
pub(crate) fn agent_summaries(agents: &[SourceInstance]) -> Vec<SessionListAgentSummary> {
    use crate::app_state::snapshot::AgentAvailability;

    let mut projected: Vec<SessionListAgentSummary> = agents
        .iter()
        .map(|agent| {
            let availability = if !agent.checked {
                AgentAvailability::Disabled
            } else if agent.conflict {
                AgentAvailability::Unavailable
            } else {
                match agent.availability {
                    SourceAvailability::Online | SourceAvailability::Stale => {
                        AgentAvailability::Online
                    }
                    SourceAvailability::Offline => AgentAvailability::Offline,
                    SourceAvailability::Unavailable => AgentAvailability::Unavailable,
                    SourceAvailability::Disabled => AgentAvailability::Disabled,
                    SourceAvailability::Unspecified => AgentAvailability::Unspecified,
                }
            };
            SessionListAgentSummary {
                agent_id: agent.agent_id.clone(),
                name: agent.name.clone(),
                origin: (!agent.product.is_empty()).then(|| agent.product.clone()),
                is_online: availability == AgentAvailability::Online,
                availability,
                needs_confirmation_count: 0,
            }
        })
        .collect();
    projected.sort_by(|left, right| {
        let rank = |status: AgentAvailability| match status {
            AgentAvailability::Online | AgentAvailability::Stale => 0u8,
            AgentAvailability::Unavailable => 1,
            AgentAvailability::Offline | AgentAvailability::Unspecified => 2,
            AgentAvailability::Disabled => 3,
        };
        rank(left.availability)
            .cmp(&rank(right.availability))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.agent_id.cmp(&right.agent_id))
    });
    projected
}

fn stamp_host_routing(row: &mut SessionRow, host_fingerprint: &str, host_label: &str) {
    row.route_key =
        crate::app_state::session_route_key(&row.host_id, host_fingerprint, &row.session_id);
    row.host_label = if host_label.trim().is_empty() {
        row.host_id.clone()
    } else {
        host_label.to_owned()
    };
}

fn decorate_rows(
    rows: &mut [SessionRow],
    agents: &[SessionListAgentSummary],
    host_fingerprint: &str,
    host_label: &str,
) {
    for row in rows {
        if !agents.is_empty() {
            if let Some(agent) = agents
                .iter()
                .find(|agent| agent.agent_id == row.instance_id)
            {
                row.agent_name = Some(agent.name.clone());
                row.agent_origin = agent.origin.clone();
            }
        }
        row.workspace_name =
            (!row.cwd.trim().is_empty()).then(|| crate::app_state::policy::display_name(&row.cwd));
        stamp_host_routing(row, host_fingerprint, host_label);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{SessionList, SessionSummary};
    use crate::app_state::error::ErrorCode;
    use crate::app_state::snapshot::SessionStatus;

    fn summary(id: &str, cwd: &str, updated: i64, archived: bool) -> SessionSummary {
        SessionSummary {
            session_id: id.into(),
            title: format!("session {id}"),
            cwd: cwd.into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: updated,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: "local".into(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived,
            instance_id: "agent".into(),
            needs_confirmation: false,
        }
    }

    fn list(sessions: Vec<SessionSummary>, source: &str, complete: bool) -> SessionList {
        SessionList {
            sessions,
            source: source.into(),
            complete,
            next_cursor: None,
            archived_count: 0,
            workspaces: Vec::new(),
        }
    }

    fn workspace(cwd: &str, instance_id: &str) -> crate::api::WorkspaceSummary {
        crate::api::WorkspaceSummary {
            cwd: cwd.into(),
            name: cwd.rsplit('/').next().unwrap_or(cwd).to_owned(),
            instance_id: instance_id.into(),
            session_count: 1,
            active_count: 0,
            latest_updated_at_unix_ms: 1,
        }
    }

    fn agent(id: &str, name: &str, online: bool) -> SessionListAgentSummary {
        SessionListAgentSummary {
            agent_id: id.into(),
            name: name.into(),
            origin: Some("dsh".into()),
            is_online: online,
            availability: if online {
                crate::app_state::snapshot::AgentAvailability::Online
            } else {
                crate::app_state::snapshot::AgentAvailability::Offline
            },
            needs_confirmation_count: 0,
        }
    }

    #[test]
    fn a_page_replaces_rows_and_projects_content() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        assert_eq!(
            store.snapshot().display_state,
            SessionListDisplayState::Loading
        );
        store.apply_page(
            token,
            "host",
            &list(
                vec![
                    summary("a", "/work/one", 10, false),
                    summary("b", "/work/two", 20, false),
                ],
                "remote",
                true,
            ),
            &HashMap::new(),
            &[agent("agent", "DSH", true)],
            false,
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Content);
        assert_eq!(snapshot.rows.len(), 2);
        assert_eq!(snapshot.rows[0].session_id, "b");
        assert_eq!(snapshot.rows[0].status, SessionStatus::Idle);
        assert_eq!(snapshot.rows[0].agent_name.as_deref(), Some("DSH"));
        assert_eq!(snapshot.rows[0].agent_origin.as_deref(), Some("dsh"));
        assert_eq!(snapshot.rows[0].workspace_name.as_deref(), Some("two"));
        assert!(!snapshot.showing_cached);
        assert_eq!(snapshot.agents.len(), 1);
        assert!(!snapshot.is_multi_agent);
    }

    #[test]
    fn cache_first_paint_shows_content_and_marks_the_source() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_cached(
            token,
            "host",
            &[summary("a", "/w", 1, false)],
            &HashMap::new(),
            &[agent("agent", "DSH", true)],
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Content);
        assert!(snapshot.showing_cached);
        assert_eq!(snapshot.rows.len(), 1);
        assert!(!snapshot.complete);
        assert!(!snapshot.has_more);
        assert_eq!(snapshot.archived_count, 0);
        assert_eq!(snapshot.workspaces.len(), 1);
    }

    #[test]
    fn reloading_live_host_ignores_cached_overlay() {
        let mut store = SessionListStore::default();
        let first = store.begin_load("host");
        store.apply_page(
            first,
            "host",
            &list(vec![summary("live-1", "/w", 10, false)], "remote", true),
            &HashMap::new(),
            &[agent("agent", "DSH", true)],
            false,
        );
        assert!(!store.snapshot().showing_cached);

        // Background reconcile (e.g. HostCatalogChanged) starts a fresh load
        // on the same Host; applying stale cached rows must not replace live
        // rows or flip `showing_cached` back to true.
        let reload = store.begin_load("host");
        store.apply_cached(
            reload,
            "host",
            &[summary("stale-1", "/w", 1, false)],
            &HashMap::new(),
            &[],
        );
        let mid = store.snapshot();
        assert!(!mid.showing_cached);
        assert_eq!(mid.rows.len(), 1);
        assert_eq!(mid.rows[0].session_id, "live-1");
        assert_eq!(mid.agents.len(), 1);
    }

    #[test]
    fn a_confirmed_empty_page_is_empty_and_an_empty_load_is_loading() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        assert_eq!(
            store.snapshot().display_state,
            SessionListDisplayState::Loading
        );
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        assert_eq!(
            store.snapshot().display_state,
            SessionListDisplayState::Empty
        );
        // No filter is active, so the unfiltered "no sessions yet" copy owns
        // this state.
        assert_eq!(store.snapshot().empty_reason, None);
    }

    #[test]
    fn a_filtered_empty_page_reports_the_filtered_reason() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        assert_eq!(store.snapshot().empty_reason, None);

        // A server-side Agent filter that matches nothing is not an empty Host.
        assert!(store.set_agent_filter(Some("missing-agent")));
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Empty);
        assert_eq!(
            snapshot.empty_reason,
            Some(SessionListEmptyReason::Filtered)
        );

        // Clearing the filter returns the unfiltered copy.
        assert!(store.set_agent_filter(None));
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        assert_eq!(store.snapshot().empty_reason, None);
    }

    #[test]
    fn a_search_with_no_matches_reports_the_filtered_reason() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![summary("a", "/w", 1, false)], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        assert!(store.set_query("does-not-match"));
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Empty);
        assert_eq!(
            snapshot.empty_reason,
            Some(SessionListEmptyReason::Filtered)
        );
    }

    #[test]
    fn an_archived_only_page_reports_the_archived_reason() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut page = list(Vec::new(), "remote", true);
        page.archived_count = 2;
        store.apply_page(token, "host", &page, &HashMap::new(), &[], false);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Empty);
        assert_eq!(
            snapshot.empty_reason,
            Some(SessionListEmptyReason::ArchivedOnly)
        );

        // Revealing archived rows projects content and drops the reason.
        assert!(store.set_shows_archived(true));
        let token = store.begin_load("host");
        let mut page = list(vec![summary("old", "/w", 1, true)], "remote", true);
        page.archived_count = 2;
        store.apply_page(token, "host", &page, &HashMap::new(), &[], false);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Content);
        assert_eq!(snapshot.empty_reason, None);
        assert_eq!(snapshot.rows.len(), 1);
    }

    #[test]
    fn an_archived_only_search_match_points_at_the_archive_toggle() {
        // A query that only matches an archived row is both filtered and
        // archived-only; the archived toggle is the direct reveal action.
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![summary("old", "/w", 1, true)], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        assert!(store.set_query("session old"));
        let token = store.begin_load("host");
        let mut page = list(Vec::new(), "remote", true);
        page.archived_count = 1;
        store.apply_page(token, "host", &page, &HashMap::new(), &[], false);
        assert_eq!(
            store.snapshot().empty_reason,
            Some(SessionListEmptyReason::ArchivedOnly)
        );
    }

    #[test]
    fn loading_failure_and_incomplete_pages_carry_no_empty_reason() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        assert_eq!(store.snapshot().empty_reason, None);
        store.fail(token, AppError::from_code("host_offline"));
        assert_eq!(store.snapshot().empty_reason, None);

        // A paged (incomplete) empty page is still loading, not empty.
        assert!(store.set_query("later"));
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", false),
            &HashMap::new(),
            &[],
            false,
        );
        assert_eq!(
            store.snapshot().display_state,
            SessionListDisplayState::Content
        );
        assert_eq!(store.snapshot().empty_reason, None);
    }

    #[test]
    fn failure_without_rows_is_failed_and_with_rows_stays_content() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.fail(token, AppError::from_code("host_offline"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Failed);
        assert!(snapshot.rows.is_empty());

        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![summary("a", "/w", 1, false)], "cache", false),
            &HashMap::new(),
            &[],
            false,
        );
        let token = store.begin_load("host");
        store.fail(token, AppError::from_code("host_offline"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Content);
        assert!(snapshot.showing_cached);
        assert_eq!(snapshot.rows.len(), 1);
    }

    /// The list window's iron rule: under one Host, a reload (and a reload whose
    /// page fails) never clears rows that are already displayed and never leaves
    /// `Content`. Only an authoritative successful page may replace the window.
    #[test]
    fn a_same_host_reload_and_its_failure_never_blank_the_window() {
        let mut store = SessionListStore::default();
        let first = store.begin_load("host");
        store.apply_page(
            first,
            "host",
            &list(vec![summary("live-1", "/w", 10, false)], "remote", true),
            &HashMap::new(),
            &[agent("agent", "DSH", true)],
            false,
        );
        assert_eq!(
            store.snapshot().display_state,
            SessionListDisplayState::Content
        );

        // A same-Host reload (background reconcile, foreground resume, pull to
        // refresh) starts while the live rows are displayed: it must not flash
        // `Loading` or drop them.
        let reload = store.begin_load("host");
        let reloading = store.snapshot();
        assert_eq!(
            reloading.display_state,
            SessionListDisplayState::Content,
            "a same-Host reload must keep the displayed window in Content"
        );
        assert_eq!(reloading.rows.len(), 1);
        assert!(reloading.error.is_none());

        // The cached overlay painted under that reload cannot regress the live
        // rows or claim the window is cache-backed.
        store.apply_cached(
            reload,
            "host",
            &[summary("stale-1", "/w", 1, false)],
            &HashMap::new(),
            &[],
        );
        let overlaid = store.snapshot();
        assert_eq!(overlaid.rows.len(), 1);
        assert_eq!(overlaid.rows[0].session_id, "live-1");
        assert_eq!(overlaid.display_state, SessionListDisplayState::Content);
        assert!(!overlaid.showing_cached);

        // The reload's page then fails. The rows stay, the window stays
        // Content, and the failure is reported beside them instead of a fake
        // cache success that would leave `showing_cached` set with no error (the
        // permanent "connecting" state) or blank the window on the next apply.
        store.fail(reload, AppError::from_code("host_offline"));
        let failed = store.snapshot();
        assert_eq!(
            failed.display_state,
            SessionListDisplayState::Content,
            "a failed same-Host reload must not blank the window"
        );
        assert_eq!(failed.rows.len(), 1);
        assert_eq!(failed.rows[0].session_id, "live-1");
        assert_eq!(
            failed.error.as_ref().map(|error| error.code),
            Some(ErrorCode::HostOffline)
        );
        assert!(
            !failed.showing_cached,
            "live rows stay live rows even while the refresh error is shown"
        );
        assert!(
            store.needs_reconcile(),
            "a reported failure makes the next connectivity recovery reconcile"
        );

        // An authoritative successful page still replaces the window.
        let replaced = store.begin_load("host");
        store.apply_page(
            replaced,
            "host",
            &list(vec![summary("live-2", "/w", 20, false)], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        let replaced = store.snapshot();
        assert_eq!(
            replaced
                .rows
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["live-2"]
        );
        assert!(replaced.error.is_none());
    }

    #[test]
    fn filters_reset_the_page_window_and_filter_rows() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut page = list(
            vec![
                summary("a", "/work/alpha", 10, false),
                summary("b", "/work/beta", 20, false),
            ],
            "remote",
            false,
        );
        page.next_cursor = Some("next".into());
        store.apply_page(token, "host", &page, &HashMap::new(), &[], false);
        assert!(store.snapshot().has_more);

        assert!(store.set_agent_filter(Some("agent")));
        assert!(!store.set_agent_filter(Some("agent")));
        let snapshot = store.snapshot();
        assert!(!snapshot.has_more);
        assert_eq!(snapshot.agent_filter.as_deref(), Some("agent"));
        // The local Agent filter still hides rows from other Agents.
        assert_eq!(snapshot.rows.len(), 2);

        assert!(store.set_cwd_filter(Some("/work/beta")));
        assert_eq!(store.snapshot().rows.len(), 1);
        assert!(!store.set_cwd_filter(Some("/work/beta")));

        assert!(store.set_query("beta"));
        assert!(!store.set_query("beta"));
        assert!(store.set_shows_archived(true));
        assert!(!store.set_shows_archived(true));
    }

    #[test]
    fn local_workspace_summaries_follow_multi_term_search_semantics() {
        let mut store = SessionListStore::default();
        let mut matched = summary("matched", "/work/beta", 20, false);
        matched.title = "alpha release".into();
        let mut archived = summary("archived", "/work/gamma/beta", 10, true);
        archived.title = "alpha notes".into();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![matched, archived], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );

        // `alpha beta` matches both rows across title and cwd even though no
        // field contains the whole phrase. Local summaries must agree with the
        // rows `matches_filters` projects for the same query.
        assert!(store.set_query("alpha beta"));
        // Changing the Agent filter recomputes the local pre-archive summary.
        assert!(store.set_agent_filter(Some("agent")));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0].session_id, "matched");
        assert_eq!(snapshot.archived_count, 1);
        assert_eq!(
            snapshot
                .workspaces
                .iter()
                .map(|workspace| workspace.cwd.as_str())
                .collect::<Vec<_>>(),
            ["/work/beta", "/work/gamma/beta"]
        );
    }

    #[test]
    fn changing_the_query_refreshes_local_workspace_summaries() {
        let mut store = SessionListStore::default();
        let mut alpha = summary("alpha", "/work/alpha", 20, false);
        alpha.title = "alpha release".into();
        let mut beta = summary("beta", "/work/beta", 10, true);
        beta.title = "beta notes".into();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![alpha, beta], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        assert_eq!(store.snapshot().archived_count, 0);
        assert!(store.snapshot().workspaces.is_empty());

        // The archive-hidden query matches only the archived row. The local
        // pre-archive summary must follow the new query immediately, like the
        // Agent and workspace filters do.
        assert!(store.set_query("beta"));
        let snapshot = store.snapshot();
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.archived_count, 1);
        assert_eq!(
            snapshot
                .workspaces
                .iter()
                .map(|workspace| workspace.cwd.as_str())
                .collect::<Vec<_>>(),
            ["/work/beta"]
        );
    }

    #[test]
    fn load_more_appends_and_failure_keeps_rows() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut first = list(vec![summary("a", "/w", 10, false)], "remote", false);
        first.next_cursor = Some("next".into());
        store.apply_page(token, "host", &first, &HashMap::new(), &[], false);
        let more = store.begin_load_more("host").expect("more");
        assert!(store.snapshot().loading_more);
        store.apply_page(
            more,
            "host",
            &list(vec![summary("b", "/w", 20, false)], "remote", true),
            &HashMap::new(),
            &[],
            true,
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.rows.len(), 2);
        assert!(!snapshot.loading_more);
        assert!(!snapshot.has_more);
        assert!(snapshot.complete);
    }

    #[test]
    fn a_created_row_is_inserted_with_agent_metadata() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[agent("agent-b", "Codex", true)],
            false,
        );
        let mut created = summary("created", "/work/new", 99, false);
        created.blank = true;
        created.instance_id = "agent-b".into();
        let created_agent = SessionListAgentSummary {
            agent_id: "agent-b".into(),
            name: "Codex".into(),
            origin: Some("codex".into()),
            is_online: true,
            availability: crate::app_state::snapshot::AgentAvailability::Online,
            needs_confirmation_count: 0,
        };
        store.insert_created("host", &created, Some(&created_agent));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.display_state, SessionListDisplayState::Content);
        assert_eq!(snapshot.rows[0].session_id, "created");
        assert!(snapshot.rows[0].blank);
        assert_eq!(snapshot.rows[0].agent_name.as_deref(), Some("Codex"));
        assert_eq!(snapshot.rows[0].workspace_name.as_deref(), Some("new"));
    }

    #[test]
    fn status_priority_and_mark_seen_transition_unread_to_idle() {
        let mut store = SessionListStore::default();
        let mut confirm = summary("confirm", "/w", 500, false);
        confirm.needs_confirmation = true;
        confirm.running = true;
        confirm.queued_prompts = 2;

        let mut running = summary("running", "/w", 400, false);
        running.running = true;
        running.queued_prompts = 1;

        let mut queued = summary("queued", "/w", 300, false);
        queued.queued_prompts = 1;

        let unread = summary("unread", "/w", 200, false);
        let idle = summary("idle", "/w", 100, false);

        let mut persisted_seen = HashMap::new();
        persisted_seen.insert("unread".into(), 150);
        persisted_seen.insert("idle".into(), 100);

        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![confirm, running, queued, unread, idle], "remote", true),
            &persisted_seen,
            &[],
            false,
        );
        let statuses: HashMap<String, SessionStatus> = store
            .snapshot()
            .rows
            .into_iter()
            .map(|row| (row.session_id, row.status))
            .collect();
        assert_eq!(statuses["confirm"], SessionStatus::NeedsConfirmation);
        assert_eq!(statuses["running"], SessionStatus::Running);
        assert_eq!(statuses["queued"], SessionStatus::Queued);
        assert_eq!(statuses["unread"], SessionStatus::Unread);
        assert_eq!(statuses["idle"], SessionStatus::Idle);

        // Opening the unread session advances its seen watermark and clears Unread.
        let rev_before = store.revision();
        store.mark_seen("host", "unread", 200);
        assert_eq!(store.revision(), rev_before + 1);
        let unread_row = store
            .snapshot()
            .rows
            .into_iter()
            .find(|row| row.session_id == "unread")
            .unwrap();
        assert_eq!(unread_row.status, SessionStatus::Idle);

        // Re-marking with the same or older timestamp is a no-op.
        store.mark_seen("host", "unread", 200);
        assert_eq!(store.revision(), rev_before + 1);
    }

    #[test]
    fn archived_rows_are_counted_before_visibility_filtering() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut page = list(
            vec![
                summary("live", "/w", 10, false),
                summary("old", "/w", 20, true),
            ],
            "remote",
            true,
        );
        page.archived_count = 1;
        page.workspaces = vec![crate::api::WorkspaceSummary {
            cwd: "/w".into(),
            name: "w".into(),
            instance_id: "agent".into(),
            session_count: 2,
            active_count: 0,
            latest_updated_at_unix_ms: 20,
        }];
        store.apply_page(token, "host", &page, &HashMap::new(), &[], false);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.archived_count, 1);
        assert_eq!(snapshot.workspaces.len(), 1);
        assert!(store.set_shows_archived(true));
        store.recompute_local_summaries();
        let snapshot = store.snapshot();
        assert_eq!(snapshot.rows.len(), 2);
    }

    #[test]
    fn a_new_host_drops_the_previous_rows_and_ignores_stale_results() {
        let mut store = SessionListStore::default();
        let token_a = store.begin_load("host-a");
        store.apply_page(
            token_a,
            "host-a",
            &list(vec![summary("a", "/w", 1, false)], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        let token_b = store.begin_load("host-b");
        let snapshot = store.snapshot();
        assert_eq!(snapshot.host_id, "host-b");
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.display_state, SessionListDisplayState::Loading);

        // A late result or failure from host-a must not overwrite host-b.
        store.apply_page(
            token_a,
            "host-a",
            &list(vec![summary("stale", "/w", 2, false)], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        store.fail(token_a, AppError::from_code("host_offline"));
        assert_eq!(store.snapshot().host_id, "host-b");
        assert!(store.snapshot().rows.is_empty());
        assert_eq!(
            store.snapshot().display_state,
            SessionListDisplayState::Loading
        );

        store.apply_page(
            token_b,
            "host-b",
            &list(vec![summary("b", "/w", 3, false)], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        assert_eq!(store.snapshot().rows.len(), 1);
        assert_eq!(store.snapshot().rows[0].session_id, "b");
    }

    #[test]
    fn multiple_agents_project_metadata_flags_and_confirmation_counts() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut codex = summary("codex-session", "/work/codex", 10, false);
        codex.instance_id = "agent-codex".into();
        codex.needs_confirmation = true;
        let mut dsh = summary("dsh-session", "/work/dsh", 20, false);
        dsh.instance_id = "agent-dsh".into();
        store.apply_page(
            token,
            "host",
            &list(vec![codex, dsh], "remote", true),
            &HashMap::new(),
            &[
                SessionListAgentSummary {
                    agent_id: "agent-codex".into(),
                    name: "Codex".into(),
                    origin: Some("codex".into()),
                    is_online: true,
                    availability: crate::app_state::snapshot::AgentAvailability::Online,
                    needs_confirmation_count: 0,
                },
                SessionListAgentSummary {
                    agent_id: "agent-dsh".into(),
                    name: "DSH".into(),
                    origin: Some("dsh".into()),
                    is_online: false,
                    availability: crate::app_state::snapshot::AgentAvailability::Offline,
                    needs_confirmation_count: 0,
                },
            ],
            false,
        );
        let snapshot = store.snapshot();
        assert!(snapshot.is_multi_agent);
        assert_eq!(snapshot.agents.len(), 2);
        assert_eq!(
            snapshot
                .agents
                .iter()
                .map(|agent| (
                    agent.name.as_str(),
                    agent.is_online,
                    agent.needs_confirmation_count
                ))
                .collect::<Vec<_>>(),
            vec![("Codex", true, 1), ("DSH", false, 0)]
        );
        // Active-first ordering puts the confirmation row before the newer idle
        // row, and each row carries its own Agent metadata.
        assert_eq!(snapshot.rows[0].session_id, "codex-session");
        assert_eq!(snapshot.rows[0].agent_name.as_deref(), Some("Codex"));
        assert_eq!(snapshot.rows[1].agent_origin.as_deref(), Some("dsh"));
        assert_eq!(snapshot.rows[1].workspace_name.as_deref(), Some("dsh"));
    }

    #[test]
    fn create_seed_prefers_the_loaded_preference_over_the_workspace_fallback() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &SessionList {
                sessions: vec![
                    summary("a", "/work/alpha/a", 10, false),
                    summary("b", "/work/alpha/b", 20, false),
                ],
                source: "remote".into(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: vec![
                    workspace("/work/alpha/a", "agent-1"),
                    workspace("/work/alpha/b", "agent-2"),
                ],
            },
            &HashMap::new(),
            &[
                agent("agent-1", "DSH", true),
                agent("agent-2", "Codex", true),
            ],
            false,
        );
        // With no remembered choice the recent-workspace parent is suggested.
        let snapshot = store.snapshot();
        assert_eq!(snapshot.create_agent_id, None);
        assert_eq!(snapshot.create_cwd.as_deref(), Some("/work/alpha/"));
        assert!(!snapshot.create_cwd_explicit_default);

        store.apply_create_preference("host", Some(("agent-2", "/work/beta")));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.create_agent_id.as_deref(), Some("agent-2"));
        assert_eq!(snapshot.create_cwd.as_deref(), Some("/work/beta"));
        assert!(!snapshot.create_cwd_explicit_default);

        // A remembered Agent that the projected rows no longer describe is
        // dropped, while the directory choice survives.
        store.apply_create_preference("host", Some(("agent-retired", "/work/beta")));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.create_agent_id, None);
        assert_eq!(snapshot.create_cwd.as_deref(), Some("/work/beta"));
    }

    #[test]
    fn an_explicit_agent_default_is_distinct_from_no_memory() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &SessionList {
                sessions: vec![summary("a", "/work/alpha", 10, false)],
                source: "remote".into(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: vec![workspace("/work/alpha", "agent-1")],
            },
            &HashMap::new(),
            &[agent("agent-1", "DSH", true)],
            false,
        );
        assert!(!store.snapshot().create_cwd_explicit_default);
        store.apply_create_preference("host", Some(("agent-1", "")));
        let snapshot = store.snapshot();
        assert!(snapshot.create_cwd_explicit_default);
        assert_eq!(snapshot.create_agent_id.as_deref(), Some("agent-1"));
        // The directory still suggests the recent-workspace parent for the
        // custom path row; only the flag tells the shell to pick Agent default.
        assert_eq!(snapshot.create_cwd.as_deref(), Some("/work/"));
    }

    #[test]
    fn create_preferences_are_host_scoped_and_reset_with_the_identity() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_create_preference("other-host", Some(("agent-1", "/work/x")));
        assert_eq!(store.snapshot().create_agent_id, None);
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[agent("agent-1", "DSH", true)],
            false,
        );
        store.apply_create_preference("host", Some(("agent-1", "/work/x")));
        assert_eq!(store.snapshot().create_agent_id.as_deref(), Some("agent-1"));
        // A Host switch drops the previous Host's remembered choice until the
        // new Host's cache preference is applied.
        store.begin_load("host-2");
        assert_eq!(store.snapshot().create_agent_id, None);
        assert!(!store.snapshot().create_cwd_explicit_default);

        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(Vec::new(), "remote", true),
            &HashMap::new(),
            &[agent("agent-1", "DSH", true)],
            false,
        );
        store.apply_create_preference("host", Some(("agent-1", "/work/x")));
        store.reset_identity();
        assert_eq!(store.snapshot().create_agent_id, None);
        assert!(!store.snapshot().create_cwd_explicit_default);
    }

    #[test]
    fn rows_carry_the_pinned_flag_and_display_sections() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut running = summary("running", "/work/alpha", 5, false);
        running.running = true;
        running.instance_id = "agent-1".into();
        let mut confirming = summary("confirm", "/work/beta", 6, false);
        confirming.needs_confirmation = true;
        confirming.instance_id = "agent-2".into();
        let mut idle = summary("idle", "/work/alpha", 7, false);
        idle.instance_id = "agent-1".into();
        store.apply_page(
            token,
            "host",
            &SessionList {
                sessions: vec![running, confirming, idle],
                source: "remote".into(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: vec![
                    workspace("/work/alpha", "agent-1"),
                    workspace("/work/beta", "agent-2"),
                ],
            },
            &HashMap::new(),
            &[
                agent("agent-1", "DSH", true),
                agent("agent-2", "Codex", false),
            ],
            false,
        );

        let snapshot = store.snapshot();
        // Pinned rows are exactly the running and needs-confirmation rows, and
        // Core's order already puts them first.
        assert_eq!(
            snapshot
                .rows
                .iter()
                .map(|row| (row.session_id.as_str(), row.pinned))
                .collect::<Vec<_>>(),
            vec![("confirm", true), ("running", true), ("idle", false)]
        );
        assert_eq!(
            snapshot
                .agent_chips
                .iter()
                .map(|chip| (chip.id.as_str(), chip.is_selected))
                .collect::<Vec<_>>(),
            vec![
                ("sessions.filter.all", true),
                ("agent-1", false),
                ("agent-2", false)
            ]
        );
        assert_eq!(
            snapshot
                .project_sections
                .iter()
                .map(|section| section.id.as_str())
                .collect::<Vec<_>>(),
            vec!["agent-1", "agent-2"]
        );
        assert_eq!(snapshot.recent_workspaces[0].agent_id, None);

        // Both derivations recompute on every list transition: a selected
        // Agent filter selects its chip and flattens the project sections.
        assert!(store.set_agent_filter(Some("agent-1")));
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot
                .agent_chips
                .iter()
                .map(|chip| (chip.id.as_str(), chip.is_selected))
                .collect::<Vec<_>>(),
            vec![
                ("sessions.filter.all", false),
                ("agent-1", true),
                ("agent-2", false)
            ]
        );
        assert_eq!(snapshot.project_sections.len(), 1);
        assert_eq!(snapshot.project_sections[0].id, "projects.all");
        // The local workspace summary is reprojected from the filtered rows, so
        // only the filtered Agent's workspace remains.
        assert_eq!(
            snapshot.project_sections[0]
                .projects
                .iter()
                .map(|project| project.cwd.as_str())
                .collect::<Vec<_>>(),
            vec!["/work/alpha"]
        );
        assert_eq!(
            snapshot
                .rows
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["running", "idle"]
        );
        // A search narrows the visible rows but never changes the chips.
        assert!(store.set_query("idle"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.agent_chips.len(), 3);
    }

    #[test]
    fn connection_presentation_reconciles_from_the_host_and_bumps_only_on_change() {
        use crate::app_state::snapshot::{HostConnectionState, SessionConnectionPresentation};

        let host_row = |state: HostConnectionState| HostRow {
            host_id: "host".into(),
            display_name: "Host".into(),
            fingerprint: String::new(),
            access_origin: None,
            online: true,
            protocol_version: 1,
            agent_count: 1,
            summary_stale: false,
            connection_state: Some(state.as_wire().to_owned()).filter(|wire| !wire.is_empty()),
            connection: state,
            connection_code: None,
            authority_lost: false,
            connection_since_unix_ms: 0,
            paired_locally: true,
            in_cloud_directory: false,
        };

        let mut store = SessionListStore::default();
        // Before any Host evidence arrives the badge reports the opening sync.
        assert_eq!(
            store.snapshot().connection_presentation,
            SessionConnectionPresentation::Connecting
        );
        let revision = store.revision();
        store.reconcile_host_connection(Some(&host_row(HostConnectionState::Connecting)));
        assert_eq!(
            store.snapshot().connection_presentation,
            SessionConnectionPresentation::Connecting
        );
        assert_eq!(
            store.revision(),
            revision,
            "an unchanged badge must not republish the list"
        );

        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![summary("a", "/w", 10, false)], "remote", true),
            &HashMap::new(),
            &[agent("agent", "DSH", true)],
            false,
        );
        let revision = store.revision();
        store.reconcile_host_connection(Some(&host_row(HostConnectionState::Connected)));
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.connection_presentation,
            SessionConnectionPresentation::Healthy {
                agent_count: Some(1)
            }
        );
        assert!(store.revision() > revision);

        let revision = store.revision();
        store.reconcile_host_connection(Some(&host_row(HostConnectionState::Connected)));
        assert_eq!(store.revision(), revision);

        // Losing the Host row resets the badge without dropping the list.
        store.reconcile_host_connection(None);
        assert_eq!(
            store.snapshot().connection_presentation,
            SessionConnectionPresentation::Connecting
        );
        assert_eq!(store.snapshot().rows.len(), 1);
    }

    #[test]
    fn live_status_sync_recomputes_the_pinned_flag_and_active_order() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(
                vec![
                    summary("a", "/work/one", 10, false),
                    summary("b", "/work/two", 20, false),
                ],
                "remote",
                true,
            ),
            &HashMap::new(),
            &[agent("agent", "DSH", true)],
            false,
        );
        // Both rows start idle and unpinned, newest first.
        assert_eq!(
            store
                .snapshot()
                .rows
                .iter()
                .map(|row| (row.session_id.as_str(), row.pinned))
                .collect::<Vec<_>>(),
            vec![("b", false), ("a", false)]
        );

        // A live State event for the open idle session starts a turn. The row
        // joins the pinned active section and Core's order puts it first.
        store.sync_live_status("host", "a", false, true, Some(0));
        let snapshot = store.snapshot();
        let running = snapshot
            .rows
            .iter()
            .find(|row| row.session_id == "a")
            .expect("row a");
        assert_eq!(running.status, SessionStatus::Running);
        assert!(
            running.pinned,
            "a row that starts running belongs to the pinned active section"
        );
        assert_eq!(
            snapshot.rows[0].session_id, "a",
            "Core's row order puts the running row first"
        );

        // The turn ends: the row leaves the pinned active section.
        store.sync_live_status("host", "a", false, false, Some(0));
        let snapshot = store.snapshot();
        let idle = snapshot
            .rows
            .iter()
            .find(|row| row.session_id == "a")
            .expect("row a");
        assert_eq!(idle.status, SessionStatus::Idle);
        assert!(!idle.pinned, "an idle row leaves the pinned active section");
        assert_eq!(snapshot.rows[0].session_id, "b");

        // A pending confirmation pins a row the same way a live turn does.
        store.sync_live_status("host", "b", true, false, Some(0));
        let snapshot = store.snapshot();
        let confirming = snapshot
            .rows
            .iter()
            .find(|row| row.session_id == "b")
            .expect("row b");
        assert_eq!(confirming.status, SessionStatus::NeedsConfirmation);
        assert!(
            confirming.pinned,
            "a row waiting for confirmation belongs to the pinned active section"
        );
        assert_eq!(snapshot.rows[0].session_id, "b");
    }

    #[test]
    fn the_next_attention_session_ignores_the_active_list_filter() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut pending = summary("pending", "/work/beta", 20, false);
        pending.needs_confirmation = true;
        store.apply_page(
            token,
            "host",
            &list(
                vec![summary("current", "/work/alpha", 10, false), pending],
                "remote",
                true,
            ),
            &HashMap::new(),
            &[agent("agent-1", "DSH", true)],
            false,
        );
        let current = crate::app_state::snapshot::SessionRef::new("host", "current");
        let select = |store: &SessionListStore| {
            crate::app_state::policy::select_next_attention_session(
                &current,
                store.inventory_rows(),
            )
            .map(|target| target.session.session_id)
        };
        assert_eq!(select(&store).as_deref(), Some("pending"));

        // A search and an Agent filter empty the visible page, but the
        // Host-scoped inventory keeps naming the pending session.
        store.set_query("no matching session");
        assert!(store.snapshot().rows.is_empty());
        assert_eq!(select(&store).as_deref(), Some("pending"));

        store.set_query("");
        store.set_agent_filter(Some("agent-2"));
        assert!(store.snapshot().rows.is_empty());
        assert_eq!(select(&store).as_deref(), Some("pending"));
    }

    #[test]
    fn stale_catalog_agent_stays_online_in_session_list_projection() {
        use crate::app_state::snapshot::AgentAvailability;

        let source = |id: &str, availability: SourceAvailability, checked: bool, conflict: bool| {
            SourceInstance {
                agent_id: id.into(),
                product: "dsh".into(),
                name: format!("DSH · {id}"),
                profile: id.into(),
                status: availability.as_str().into(),
                conflict,
                sessions: if checked { 601 } else { 0 },
                clients: 1,
                last_seen_unix_ms: 100,
                current_instance_id: None,
                availability,
                capabilities: crate::api::SessionCapabilities::default(),
                checked,
                store_scope: "isolated".into(),
            }
        };

        let projected = agent_summaries(&[
            source("disabled", SourceAvailability::Disabled, false, false),
            source("offline", SourceAvailability::Offline, true, false),
            source("unavailable", SourceAvailability::Unavailable, true, true),
            source("stale", SourceAvailability::Stale, true, false),
            source("online", SourceAvailability::Online, true, false),
        ]);
        // Ordered Online -> Unavailable -> Offline -> Disabled (alphabetical within tier).
        assert_eq!(
            projected
                .iter()
                .map(|a| (a.agent_id.as_str(), a.availability, a.is_online))
                .collect::<Vec<_>>(),
            vec![
                ("online", AgentAvailability::Online, true),
                ("stale", AgentAvailability::Online, true),
                ("unavailable", AgentAvailability::Unavailable, false),
                ("offline", AgentAvailability::Offline, false),
                ("disabled", AgentAvailability::Disabled, false),
            ]
        );
    }

    #[test]
    fn no_enabled_agents_projects_empty_reason_and_preserves_disabled_catalog() {
        use crate::app_state::snapshot::AgentAvailability;

        let mut store = SessionListStore::default();
        let token = store.begin_load("host-1");
        let disabled = vec![SessionListAgentSummary {
            agent_id: "dsh-web".into(),
            name: "DSH · web".into(),
            origin: Some("web".into()),
            is_online: false,
            availability: AgentAvailability::Disabled,
            needs_confirmation_count: 0,
        }];
        store.apply_no_enabled_agents(token, "host-1", &disabled);
        let snap = store.snapshot();
        assert_eq!(snap.display_state, SessionListDisplayState::Empty);
        assert_eq!(
            snap.empty_reason,
            Some(SessionListEmptyReason::NoEnabledAgents)
        );
        assert!(snap.error.is_none());
        assert_eq!(snap.agents, disabled);

        // A later failed load keeps any freshly projected Agents instead of dropping them.
        let token2 = store.begin_load("host-1");
        store.apply_agents(token2, "host-1", &disabled);
        store.fail(token2, AppError::new(crate::app_state::ErrorCode::Timeout));
        let failed = store.snapshot();
        assert_eq!(failed.display_state, SessionListDisplayState::Failed);
        assert_eq!(failed.empty_reason, None);
        assert_eq!(failed.agents, disabled);
    }

    #[test]
    fn disabling_the_filtered_agent_clears_the_hidden_filter() {
        use crate::app_state::snapshot::AgentAvailability;

        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut row = summary("s1", "/work/one", 10, false);
        row.instance_id = "agent-1".into();
        store.apply_page(
            token,
            "host",
            &list(vec![row], "remote", true),
            &HashMap::new(),
            &[
                agent("agent-1", "Agent one", true),
                agent("agent-2", "Agent two", true),
            ],
            false,
        );
        assert!(store.set_agent_filter(Some("agent-1")));
        assert_eq!(
            store.page_request("host").instance_id.as_deref(),
            Some("agent-1")
        );

        let token = store.begin_load("host");
        let mut disabled = agent("agent-1", "Agent one", false);
        disabled.availability = AgentAvailability::Disabled;
        store.apply_agents(
            token,
            "host",
            &[disabled, agent("agent-2", "Agent two", true)],
        );

        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.agent_filter, None,
            "a filter for an Agent that is no longer enabled must not stay hidden"
        );
        assert_eq!(
            store.page_request("host").instance_id,
            None,
            "the next reload must query the remaining enabled Agents"
        );
        assert!(
            snapshot.agent_chips.is_empty(),
            "one enabled Agent no longer needs the multi-Agent chip row"
        );
    }

    #[test]
    fn explicit_unknown_agent_filter_stays_active_and_projects_filtered_empty() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![summary("s1", "/work/one", 10, false)], "remote", true),
            &HashMap::new(),
            &[agent("agent-1", "Agent one", true)],
            false,
        );
        assert!(store.set_agent_filter(Some("agent-missing")));

        let token = store.begin_load("host");
        store.apply_page(
            token,
            "host",
            &list(vec![], "remote", true),
            &HashMap::new(),
            &[agent("agent-1", "Agent one", true)],
            false,
        );

        let snapshot = store.snapshot();
        assert_eq!(snapshot.agent_filter.as_deref(), Some("agent-missing"));
        assert_eq!(
            snapshot.empty_reason,
            Some(crate::app_state::snapshot::SessionListEmptyReason::Filtered)
        );
    }

    #[test]
    fn disabled_agent_is_not_a_create_or_recent_workspace_target() {
        use crate::app_state::snapshot::AgentAvailability;

        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut retired = agent("retired", "Retired", false);
        retired.availability = AgentAvailability::Disabled;
        let active = agent("active", "Active", true);
        let mut page = list(vec![], "remote", true);
        page.workspaces = vec![
            workspace("/work/retired", "retired"),
            workspace("/work/active", "active"),
        ];
        store.apply_page(
            token,
            "host",
            &page,
            &HashMap::new(),
            &[retired, active],
            false,
        );
        store.apply_create_preference("host", Some(("retired", "/work/retired")));

        assert_eq!(
            store.resolve_agent_id(None).as_deref(),
            Some("active"),
            "the single enabled Agent is the attribution target even with disabled metadata rows"
        );
        let snapshot = store.snapshot();
        assert_ne!(snapshot.create_agent_id.as_deref(), Some("retired"));
        assert!(
            snapshot
                .recent_workspaces
                .iter()
                .all(|variant| variant.agent_id.as_deref() != Some("retired")),
            "recent-workspace variants follow enabled Agents only"
        );
    }

    #[test]
    fn new_desktop_session_after_baseline_is_unread_while_older_pages_stay_idle() {
        let mut store = SessionListStore::default();
        let token1 = store.begin_load("host-1");
        let existing = summary("old-1", "/w", 1_000, false);
        store.apply_page(
            token1,
            "host-1",
            &list(vec![existing.clone()], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        // Cold start baselines existing sessions as Idle.
        assert_eq!(store.snapshot().rows[0].status, SessionStatus::Idle);

        // A brand-new session created on desktop (updated_at > host_baseline)
        // arrives as Unread, while an older historical session stays Idle.
        let token2 = store.begin_load("host-1");
        let desktop_new = summary("desktop-new", "/w", 2_000, false);
        let older_page = summary("older-page", "/w", 500, false);
        store.apply_page(
            token2,
            "host-1",
            &list(vec![desktop_new, existing, older_page], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        let statuses: HashMap<_, _> = store
            .snapshot()
            .rows
            .into_iter()
            .map(|row| (row.session_id, row.status))
            .collect();
        assert_eq!(statuses["desktop-new"], SessionStatus::Unread);
        assert_eq!(statuses["old-1"], SessionStatus::Idle);
        assert_eq!(statuses["older-page"], SessionStatus::Idle);

        // Opening the new desktop session clears Unread.
        store.mark_seen("host-1", "desktop-new", 2_000);
        let after = store
            .snapshot()
            .rows
            .into_iter()
            .find(|row| row.session_id == "desktop-new")
            .expect("desktop-new");
        assert_eq!(after.status, SessionStatus::Idle);
    }

    #[test]
    fn cwd_filter_and_query_preserve_host_workspaces_without_shrinking() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host-1");
        let mut initial = list(
            vec![summary("s1", "/work/alpha", 30, false)],
            "remote",
            true,
        );
        initial.workspaces = vec![
            workspace("/work/alpha", "agent-a"),
            workspace("/work/beta", "agent-a"),
            workspace("/work/gamma", "agent-b"),
        ];
        store.apply_page(token, "host-1", &initial, &HashMap::new(), &[], false);
        assert_eq!(store.snapshot().workspaces.len(), 3);

        // Selecting one workspace keeps the full Host catalog intact before and
        // after the filtered page lands.
        assert!(store.set_cwd_filter(Some("/work/alpha")));
        assert_eq!(store.snapshot().workspaces.len(), 3);

        let token2 = store.begin_load("host-1");
        let mut scoped = list(
            vec![summary("s1", "/work/alpha", 40, false)],
            "remote",
            true,
        );
        scoped.workspaces = vec![workspace("/work/alpha", "agent-a")];
        store.apply_page(token2, "host-1", &scoped, &HashMap::new(), &[], false);
        assert_eq!(store.snapshot().workspaces.len(), 3);

        // Clearing the workspace filter must never shrink workspaces while the
        // unfiltered reload is in flight.
        assert!(store.set_cwd_filter(None));
        assert_eq!(store.snapshot().workspaces.len(), 3);

        // Search preserves Host workspaces too, while Agent filter narrows to
        // that Agent's workspaces.
        assert!(store.set_query("alpha"));
        assert_eq!(store.snapshot().workspaces.len(), 3);
        assert!(store.set_agent_filter(Some("agent-a")));
        assert_eq!(
            store
                .snapshot()
                .workspaces
                .iter()
                .map(|w| w.cwd.as_str())
                .collect::<Vec<_>>(),
            ["/work/alpha", "/work/beta"]
        );

        // Switching Host clears the cached Host workspace catalog.
        let _ = store.begin_load("host-2");
        assert!(store.snapshot().workspaces.is_empty());
    }

    #[test]
    fn switching_agent_filter_clears_incompatible_cwd_and_query_preserves_counts() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host-1");
        let mut initial = list(
            vec![summary("s1", "/work/alpha", 30, false)],
            "remote",
            true,
        );
        let mut alpha = workspace("/work/alpha", "agent-a");
        alpha.session_count = 7;
        let mut gamma = workspace("/work/gamma", "agent-b");
        gamma.session_count = 4;
        initial.workspaces = vec![alpha, gamma];
        store.apply_page(token, "host-1", &initial, &HashMap::new(), &[], false);

        // Search page with reduced hit counts must not overwrite authoritative
        // Host workspace session counts.
        assert!(store.set_query("s1"));
        let token_q = store.begin_load("host-1");
        let mut q_page = list(
            vec![summary("s1", "/work/alpha", 30, false)],
            "remote",
            true,
        );
        let mut hit = workspace("/work/alpha", "agent-a");
        hit.session_count = 1;
        q_page.workspaces = vec![hit];
        store.apply_page(token_q, "host-1", &q_page, &HashMap::new(), &[], false);
        assert_eq!(
            store
                .snapshot()
                .workspaces
                .iter()
                .find(|w| w.cwd == "/work/alpha")
                .expect("alpha")
                .session_count,
            7
        );

        // Selecting /work/alpha (agent-a only) then switching Agent filter to
        // agent-b must clear the now-invisible cwd_filter.
        assert!(store.set_query(""));
        assert!(store.set_cwd_filter(Some("/work/alpha")));
        assert_eq!(store.snapshot().cwd_filter.as_deref(), Some("/work/alpha"));
        assert!(store.set_agent_filter(Some("agent-b")));
        assert_eq!(store.snapshot().cwd_filter, None);
    }

    #[test]
    fn reconcile_disabled_agent_filter_does_not_overwrite_host_workspaces() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host-1");
        let mut initial = list(
            vec![summary("s1", "/work/alpha", 30, false)],
            "remote",
            true,
        );
        initial.workspaces = vec![
            workspace("/work/alpha", "agent-a"),
            workspace("/work/beta", "agent-b"),
        ];
        store.apply_page(
            token,
            "host-1",
            &initial,
            &HashMap::new(),
            &[agent("agent-a", "A", true), agent("agent-b", "B", true)],
            false,
        );

        // Request was scoped to agent-a, which becomes Disabled in the reply.
        assert!(store.set_agent_filter(Some("agent-a")));
        let token2 = store.begin_load("host-1");
        let mut filtered_reply = list(vec![], "remote", true);
        filtered_reply.workspaces = vec![workspace("/work/alpha", "agent-a")];
        let mut disabled_a = agent("agent-a", "A", false);
        disabled_a.availability = crate::app_state::snapshot::AgentAvailability::Disabled;
        store.apply_page(
            token2,
            "host-1",
            &filtered_reply,
            &HashMap::new(),
            &[disabled_a, agent("agent-b", "B", true)],
            false,
        );

        // Reconciling agent-a to None must NOT treat `filtered_reply` as an
        // unfiltered Host page and wipe /work/beta from host_workspaces.
        assert_eq!(store.snapshot().agent_filter, None);
        assert_eq!(store.snapshot().workspaces.len(), 2);
    }

    #[test]
    fn hidden_agent_needs_confirmation_count_survives_agent_filter() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host-1");
        let mut s_a = summary("s-a", "/work/alpha", 30, false);
        s_a.instance_id = "agent-a".to_owned();
        let mut s_b = summary("s-b", "/work/beta", 40, false);
        s_b.instance_id = "agent-b".to_owned();
        s_b.needs_confirmation = true;
        let initial = list(vec![s_a, s_b], "remote", true);
        store.apply_page(
            token,
            "host-1",
            &initial,
            &HashMap::new(),
            &[agent("agent-a", "A", true), agent("agent-b", "B", true)],
            false,
        );

        // Filtering to agent-a hides s-b from `rows`, yet agent-b must still
        // report `needs_confirmation_count == 1` so UI attention cues fire.
        assert!(store.set_agent_filter(Some("agent-a")));
        let snap = store.snapshot();
        assert_eq!(snap.rows.len(), 1);
        let agent_a = snap
            .agents
            .iter()
            .find(|a| a.agent_id == "agent-a")
            .expect("agent-a");
        let agent_b = snap
            .agents
            .iter()
            .find(|a| a.agent_id == "agent-b")
            .expect("agent-b");
        assert_eq!(agent_a.needs_confirmation_count, 0);
        assert_eq!(agent_b.needs_confirmation_count, 1);
    }

    #[test]
    fn scoped_page_updates_existing_and_merges_new_host_workspaces_sorted_and_query_never_pollutes()
    {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host-1");
        let mut alpha = workspace("/work/alpha", "agent-a");
        alpha.session_count = 3;
        alpha.active_count = 0;
        alpha.latest_updated_at_unix_ms = 100;
        let mut beta = workspace("/work/beta", "agent-a");
        beta.session_count = 2;
        beta.latest_updated_at_unix_ms = 200;
        let mut initial = list(
            vec![summary("s1", "/work/alpha", 100, false)],
            "remote",
            true,
        );
        initial.workspaces = vec![beta, alpha];
        store.apply_page(token, "host-1", &initial, &HashMap::new(), &[], false);

        // Non-query scoped refresh updates existing workspace counts in place
        // and merges newly discovered workspaces sorted by recency.
        assert!(store.set_cwd_filter(Some("/work/alpha")));
        let token2 = store.begin_load("host-1");
        let mut alpha_updated = workspace("/work/alpha", "agent-a");
        alpha_updated.session_count = 4;
        alpha_updated.active_count = 1;
        alpha_updated.latest_updated_at_unix_ms = 300;
        let mut gamma = workspace("/work/gamma", "agent-a");
        gamma.session_count = 1;
        gamma.latest_updated_at_unix_ms = 250;
        let mut scoped = list(
            vec![summary("s1", "/work/alpha", 300, false)],
            "remote",
            true,
        );
        scoped.workspaces = vec![alpha_updated, gamma];
        store.apply_page(token2, "host-1", &scoped, &HashMap::new(), &[], false);

        let workspaces = store.snapshot().workspaces;
        assert_eq!(
            workspaces
                .iter()
                .map(|w| w.cwd.as_str())
                .collect::<Vec<_>>(),
            ["/work/alpha", "/work/gamma", "/work/beta"]
        );
        assert_eq!(workspaces[0].session_count, 4);
        assert_eq!(workspaces[0].active_count, 1);

        // A query-scoped page with a newly seen workspace must NOT pollute
        // `host_workspaces` with partial hit counts.
        assert!(store.set_query("delta"));
        let token3 = store.begin_load("host-1");
        let mut query_reply = list(vec![], "remote", true);
        query_reply.workspaces = vec![workspace("/work/delta", "agent-a")];
        store.apply_page(token3, "host-1", &query_reply, &HashMap::new(), &[], false);
        assert!(!store
            .snapshot()
            .workspaces
            .iter()
            .any(|w| w.cwd == "/work/delta"));
    }

    #[test]
    fn host_workspaces_lifecycle_shared_cwd_unfiltered_replace_and_clears() {
        let mut store = SessionListStore::default();
        let token0 = store.begin_load("host-1");
        // When host_workspaces is empty, set_agent_filter preserves cwd_filter.
        assert!(store.set_cwd_filter(Some("/work/shared")));
        assert!(store.set_agent_filter(Some("agent-a")));
        assert_eq!(store.snapshot().cwd_filter.as_deref(), Some("/work/shared"));

        // Scoped fallback when host_workspaces is empty uses incoming workspaces.
        let mut fallback_page = list(vec![], "remote", true);
        fallback_page.workspaces = vec![workspace("/work/shared", "agent-a")];
        store.apply_page(
            token0,
            "host-1",
            &fallback_page,
            &HashMap::new(),
            &[],
            false,
        );
        assert_eq!(store.snapshot().workspaces.len(), 1);

        // Unfiltered page replaces host_workspaces completely.
        assert!(store.set_agent_filter(None));
        assert!(store.set_cwd_filter(None));
        let token1 = store.begin_load("host-1");
        let mut full = list(
            vec![summary("s1", "/work/shared", 50, false)],
            "remote",
            true,
        );
        full.workspaces = vec![
            workspace("/work/shared", "agent-a"),
            workspace("/work/shared", "agent-b"),
            workspace("/work/only-a", "agent-a"),
        ];
        store.apply_page(token1, "host-1", &full, &HashMap::new(), &[], false);
        assert_eq!(store.snapshot().workspaces.len(), 3);

        // Switching to another Agent that shares the same cwd preserves cwd_filter.
        assert!(store.set_cwd_filter(Some("/work/shared")));
        assert!(store.set_agent_filter(Some("agent-b")));
        assert_eq!(store.snapshot().cwd_filter.as_deref(), Some("/work/shared"));
        // Clearing agent_filter to None also preserves cwd_filter.
        assert!(store.set_agent_filter(None));
        assert_eq!(store.snapshot().cwd_filter.as_deref(), Some("/work/shared"));

        // Toggling shows_archived while cwd_filter is active preserves host_workspaces.
        assert!(store.set_shows_archived(true));
        assert_eq!(store.snapshot().workspaces.len(), 3);

        // apply_no_enabled_agents clears host_workspaces.
        let token2 = store.begin_load("host-1");
        store.apply_no_enabled_agents(token2, "host-1", &[]);
        assert!(store.snapshot().workspaces.is_empty());

        // Repopulate and verify reset_identity clears host_workspaces.
        assert!(store.set_cwd_filter(None));
        let token3 = store.begin_load("host-1");
        store.apply_page(token3, "host-1", &full, &HashMap::new(), &[], false);
        assert_eq!(store.snapshot().workspaces.len(), 3);
        store.reset_identity();
        assert!(store.snapshot().workspaces.is_empty());
    }

    #[test]
    fn cached_inventory_growth_invalidates_attention_and_failed_send_caches() {
        let mut store = SessionListStore::default();
        let first = store.begin_load("host");
        store.apply_page(
            first,
            "host",
            &list(vec![summary("live-1", "/w", 10, false)], "remote", true),
            &HashMap::new(),
            &[],
            false,
        );
        let open = crate::app_state::snapshot::SessionRef::new("host", "live-1");
        // A background reconcile starts (bumps the list revision) while live
        // rows stay displayed. Warm the attention and failed-send caches at
        // that revision against the current inventory.
        let reload = store.begin_load("host");
        assert!(!store.snapshot().showing_cached);
        assert!(store.next_attention_session(&open).is_none());
        let failed: std::collections::HashSet<&str> = ["cached-pending"].into_iter().collect();
        store.sync_failed_sends(&failed);
        assert!(!store.inventory.contains_key("cached-pending"));
        store.reset_perf_counters();
        // The cached overlay now hydrates a hidden NeedsConfirmation row into
        // inventory without changing the visible live rows.
        let mut hidden = summary("cached-pending", "/work/other", 1, false);
        hidden.needs_confirmation = true;
        store.apply_cached(reload, "host", &[hidden.clone()], &HashMap::new(), &[]);
        assert_eq!(store.snapshot().rows.len(), 1, "visible live rows stay put");
        let target = store.next_attention_session(&open);
        assert_eq!(
            target
                .as_ref()
                .map(|target| target.session.session_id.as_str()),
            Some("cached-pending"),
            "cached inventory growth must invalidate the cached next-attention selection"
        );
        assert!(
            store.perf_attention_visits() > 0,
            "next-attention must rescan after cached inventory growth"
        );
        // The outbox reconciler calls sync_failed_sends with the same id set;
        // the freshly hydrated inventory row must receive its badge without
        // waiting for the page response.
        store.sync_failed_sends(&failed);
        assert!(
            store
                .inventory
                .get("cached-pending")
                .is_some_and(|row| row.has_failed_send),
            "a newly hydrated inventory row must receive the failed-send badge"
        );
        assert!(
            store.perf_failed_sends_visits() > 0,
            "failed-send projection must rescan after cached inventory growth"
        );
        // A normal mutate runs failed-send projection before display
        // reconciliation; warm attention at the resulting revision, as the
        // reconciler loop does. Re-applying the same cached overlay (no
        // inventory growth) must then keep both PERF-004 caches warm and not
        // bump the revision.
        let revision_after_growth = store.revision();
        store.reset_perf_counters();
        assert!(store.next_attention_session(&open).is_some());
        store.reset_perf_counters();
        store.apply_cached(reload, "host", &[hidden], &HashMap::new(), &[]);
        assert_eq!(
            store.revision(),
            revision_after_growth,
            "an unchanged cached overlay must not invalidate cached projections"
        );
        assert!(store.next_attention_session(&open).is_some());
        assert_eq!(
            store.perf_attention_visits(),
            0,
            "unchanged inventory keeps the attention cache warm"
        );
        store.sync_failed_sends(&failed);
        assert_eq!(
            store.perf_failed_sends_visits(),
            0,
            "unchanged failed-id set and list revision keep failed-send projection cached"
        );
    }

    // a stale in-flight page must not drop a locally inserted row.

    fn sorted_row_ids(store: &SessionListStore) -> Vec<String> {
        let mut ids: Vec<String> = store
            .snapshot()
            .rows
            .into_iter()
            .map(|row| row.session_id)
            .collect();
        ids.sort();
        ids
    }

    #[test]
    fn bp134_stale_page_keeps_locally_created_row_and_workspace_summary() {
        let mut store = SessionListStore::default();
        let initial_token = store.begin_load("host");
        let mut initial = list(vec![summary("old", "/work/old", 10, false)], "remote", true);
        initial.workspaces = vec![workspace("/work/old", "agent")];
        store.apply_page(initial_token, "host", &initial, &HashMap::new(), &[], false);

        let token = store.begin_load("host");
        let created = summary("created", "/work/new", 99, false);
        store.insert_created("host", &created, None);
        // The created row updates the local workspace summary immediately.
        let local = store.snapshot();
        assert_eq!(sorted_row_ids(&store), ["created", "old"]);
        let eager = local
            .workspaces
            .iter()
            .find(|workspace| workspace.cwd == "/work/new")
            .expect("the created row's workspace is projected before the page returns");
        assert_eq!(eager.session_count, 1);

        // The page started before the create returns without the new row.
        let mut stale = list(vec![summary("old", "/work/old", 10, false)], "remote", true);
        stale.workspaces = vec![workspace("/work/old", "agent")];
        store.apply_page(token, "host", &stale, &HashMap::new(), &[], false);
        assert_eq!(
            sorted_row_ids(&store),
            ["created", "old"],
            "a stale non-append page must not drop a locally created row"
        );
        let snapshot = store.snapshot();
        let created_workspace = snapshot
            .workspaces
            .iter()
            .find(|workspace| workspace.cwd == "/work/new")
            .expect("the stale page's workspace catalog must include the created row's workspace");
        assert_eq!(created_workspace.session_count, 1);
        let old_workspace = snapshot
            .workspaces
            .iter()
            .find(|workspace| workspace.cwd == "/work/old")
            .expect("the page's existing workspace remains");
        assert_eq!(old_workspace.session_count, 1);

        // A fresh page that started after the local insert is authoritative and
        // replaces the optimistic row normally.
        let fresh_token = store.begin_load("host");
        let mut fresh = list(vec![summary("old", "/work/old", 10, false)], "remote", true);
        fresh.workspaces = vec![workspace("/work/old", "agent")];
        store.apply_page(fresh_token, "host", &fresh, &HashMap::new(), &[], false);
        assert_eq!(
            sorted_row_ids(&store),
            ["old"],
            "a page started after the mutation remains the authoritative replacement"
        );
    }

    #[test]
    fn bp134_stale_page_keeps_locally_forked_row_and_workspace_count() {
        let mut store = SessionListStore::default();
        let initial_token = store.begin_load("host");
        let mut initial = list(
            vec![summary("parent", "/work/shared", 10, false)],
            "remote",
            true,
        );
        let mut shared = workspace("/work/shared", "agent");
        shared.session_count = 1;
        initial.workspaces = vec![shared];
        store.apply_page(initial_token, "host", &initial, &HashMap::new(), &[], false);

        let token = store.begin_load("host");
        let child = summary("child", "/work/shared", 99, false);
        store.upsert_row("host", &child, &[]);
        let eager = store
            .snapshot()
            .workspaces
            .into_iter()
            .find(|workspace| workspace.cwd == "/work/shared")
            .expect("shared workspace");
        assert_eq!(
            eager.session_count, 2,
            "the locally forked row increments its workspace count immediately"
        );

        let mut stale = list(
            vec![summary("parent", "/work/shared", 10, false)],
            "remote",
            true,
        );
        let mut stale_shared = workspace("/work/shared", "agent");
        stale_shared.session_count = 1;
        stale.workspaces = vec![stale_shared];
        store.apply_page(token, "host", &stale, &HashMap::new(), &[], false);
        assert_eq!(
            sorted_row_ids(&store),
            ["child", "parent"],
            "a stale page must not drop the locally inserted fork row"
        );
        let snapshot = store.snapshot();
        let shared = snapshot
            .workspaces
            .iter()
            .find(|workspace| workspace.cwd == "/work/shared")
            .expect("shared workspace");
        assert_eq!(
            shared.session_count, 2,
            "the stale page's count must include the preserved local row"
        );
    }

    #[test]
    fn bp134_append_page_keeps_local_row_workspace_and_merges_rows() {
        let mut store = SessionListStore::default();
        let initial_token = store.begin_load("host");
        let mut initial = list(vec![summary("a", "/work/a", 10, false)], "remote", false);
        initial.next_cursor = Some("next".to_owned());
        initial.workspaces = vec![workspace("/work/a", "agent")];
        store.apply_page(initial_token, "host", &initial, &HashMap::new(), &[], false);

        let more = store.begin_load_more("host").expect("load more");
        // A fork child at a new workspace is inserted while the append page is
        // still in flight.
        store.upsert_row("host", &summary("child", "/work/child", 99, false), &[]);
        let mut append = list(vec![summary("b", "/work/a", 20, false)], "remote", true);
        let mut a_workspace = workspace("/work/a", "agent");
        a_workspace.session_count = 2;
        append.workspaces = vec![a_workspace];
        store.apply_page(more, "host", &append, &HashMap::new(), &[], true);

        assert_eq!(sorted_row_ids(&store), ["a", "b", "child"]);
        let snapshot = store.snapshot();
        let workspace_a = snapshot
            .workspaces
            .iter()
            .find(|workspace| workspace.cwd == "/work/a")
            .expect("a workspace");
        assert_eq!(workspace_a.session_count, 2);
        let workspace_child = snapshot
            .workspaces
            .iter()
            .find(|workspace| workspace.cwd == "/work/child")
            .expect("the append page's workspace catalog must include the local row");
        assert_eq!(workspace_child.session_count, 1);
        assert!(snapshot.complete);
        assert!(!snapshot.loading_more);
    }

    // a later page must not fold a locally inserted row again when the
    // accepted page's whole-inventory workspace catalog already counts it.

    fn workspace_counts(
        cwd: &str,
        instance_id: &str,
        session_count: u32,
        active_count: u32,
        latest_updated_at_unix_ms: i64,
    ) -> crate::api::WorkspaceSummary {
        crate::api::WorkspaceSummary {
            cwd: cwd.into(),
            name: cwd.rsplit('/').next().unwrap_or(cwd).to_owned(),
            instance_id: instance_id.into(),
            session_count,
            active_count,
            latest_updated_at_unix_ms,
        }
    }

    fn workspace_totals(store: &SessionListStore) -> Vec<(String, u32, u32)> {
        let mut totals: Vec<(String, u32, u32)> = store
            .snapshot()
            .workspaces
            .into_iter()
            .map(|workspace| {
                (
                    workspace.cwd,
                    workspace.session_count,
                    workspace.active_count,
                )
            })
            .collect();
        totals.sort();
        totals
    }

    #[test]
    fn bp158_append_after_full_page_with_local_row_keeps_workspace_counts() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        // The user creates an active session while the full page is in flight;
        // the confirmed receipt is applied locally before the page lands.
        let mut created = summary("created", "/work/shared", 99, false);
        created.running = true;
        store.insert_created("host", &created, None);

        // The Host's full-page snapshot happened after the create, so its rows
        // and whole-inventory workspace catalog already count the local row.
        let mut full = list(
            vec![
                created.clone(),
                summary("old-1", "/work/shared", 10, false),
                summary("old-2", "/work/old", 5, false),
            ],
            "remote",
            false,
        );
        full.next_cursor = Some("cursor-1".to_owned());
        full.workspaces = vec![
            workspace_counts("/work/shared", "agent", 2, 1, 99),
            workspace_counts("/work/old", "agent", 1, 0, 5),
        ];
        store.apply_page(token, "host", &full, &HashMap::new(), &[], false);
        assert_eq!(sorted_row_ids(&store), ["created", "old-1", "old-2"]);
        assert_eq!(
            workspace_totals(&store),
            vec![
                ("/work/old".to_owned(), 1, 0),
                ("/work/shared".to_owned(), 2, 1),
            ],
            "the accepted full page already counts the locally inserted row"
        );

        // Load More uses the still-valid cursor. The append rows are older and
        // omit the newest local row, but the append response's full inventory
        // catalog still counts it.
        let more = store.begin_load_more("host").expect("load more");
        let mut append = list(
            vec![summary("older-3", "/work/old", 1, false)],
            "remote",
            true,
        );
        append.workspaces = vec![
            workspace_counts("/work/shared", "agent", 2, 1, 99),
            workspace_counts("/work/old", "agent", 2, 0, 5),
        ];
        store.apply_page(more, "host", &append, &HashMap::new(), &[], true);

        assert_eq!(
            sorted_row_ids(&store),
            ["created", "old-1", "old-2", "older-3"]
        );
        assert_eq!(
            workspace_totals(&store),
            vec![
                ("/work/old".to_owned(), 2, 0),
                ("/work/shared".to_owned(), 2, 1),
            ],
            "Load More must not fold a local row that the append catalog already counts"
        );
    }

    #[test]
    fn bp158_append_after_full_page_with_multiple_local_rows_keeps_counts() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut created_active = summary("created-active", "/work/shared", 99, false);
        created_active.running = true;
        store.insert_created("host", &created_active, None);
        store.upsert_row(
            "host",
            &summary("fork-idle", "/work/shared", 98, false),
            &[],
        );
        store.insert_created(
            "host",
            &summary("created-new", "/work/new", 97, false),
            None,
        );
        // Both local write paths fold their contribution once immediately.
        assert_eq!(
            workspace_totals(&store),
            vec![
                ("/work/new".to_owned(), 1, 0),
                ("/work/shared".to_owned(), 2, 1),
            ]
        );

        let mut full = list(
            vec![
                created_active.clone(),
                summary("fork-idle", "/work/shared", 98, false),
                summary("created-new", "/work/new", 97, false),
                summary("old-shared", "/work/shared", 10, false),
                summary("old-other", "/work/old", 5, false),
            ],
            "remote",
            false,
        );
        full.next_cursor = Some("cursor-2".to_owned());
        full.workspaces = vec![
            workspace_counts("/work/shared", "agent", 3, 1, 99),
            workspace_counts("/work/new", "agent", 1, 0, 97),
            workspace_counts("/work/old", "agent", 1, 0, 5),
        ];
        store.apply_page(token, "host", &full, &HashMap::new(), &[], false);
        assert_eq!(
            sorted_row_ids(&store),
            [
                "created-active",
                "created-new",
                "fork-idle",
                "old-other",
                "old-shared",
            ]
        );
        assert_eq!(
            workspace_totals(&store),
            vec![
                ("/work/new".to_owned(), 1, 0),
                ("/work/old".to_owned(), 1, 0),
                ("/work/shared".to_owned(), 3, 1),
            ],
            "the full page already counts every locally inserted row"
        );

        let more = store.begin_load_more("host").expect("load more");
        let mut append = list(
            vec![
                summary("older-shared", "/work/shared", 4, false),
                summary("older-other", "/work/old", 3, false),
            ],
            "remote",
            true,
        );
        append.workspaces = vec![
            workspace_counts("/work/shared", "agent", 4, 1, 99),
            workspace_counts("/work/new", "agent", 1, 0, 97),
            workspace_counts("/work/old", "agent", 2, 0, 5),
        ];
        store.apply_page(more, "host", &append, &HashMap::new(), &[], true);

        assert_eq!(
            sorted_row_ids(&store),
            [
                "created-active",
                "created-new",
                "fork-idle",
                "old-other",
                "old-shared",
                "older-other",
                "older-shared",
            ]
        );
        assert_eq!(
            workspace_totals(&store),
            vec![
                ("/work/new".to_owned(), 1, 0),
                ("/work/old".to_owned(), 2, 0),
                ("/work/shared".to_owned(), 4, 1),
            ],
            "Load More must not add the locally inserted rows a second time"
        );
    }

    #[test]
    fn bp158_filtered_append_after_full_page_with_local_row_keeps_counts() {
        let agents = [agent("agent-a", "A", true), agent("agent-b", "B", true)];
        let mut store = SessionListStore::default();
        // Warm the Host-level catalog with both Agents' workspaces.
        let initial = store.begin_load("host-1");
        let mut a1 = summary("a1", "/work/a", 20, false);
        a1.instance_id = "agent-a".into();
        let mut b1 = summary("b1", "/work/b", 10, false);
        b1.instance_id = "agent-b".into();
        let mut warm = list(vec![a1.clone(), b1], "remote", true);
        warm.workspaces = vec![
            workspace_counts("/work/a", "agent-a", 1, 0, 20),
            workspace_counts("/work/b", "agent-b", 1, 0, 10),
        ];
        store.apply_page(initial, "host-1", &warm, &HashMap::new(), &agents, false);
        assert!(store.set_agent_filter(Some("agent-a")));

        // A filtered full page starts, then a running agent-a session is
        // created while it is in flight; the filtered snapshot already
        // includes it and its workspace catalog counts it.
        let token = store.begin_load("host-1");
        let mut created = summary("created", "/work/a", 99, false);
        created.instance_id = "agent-a".into();
        created.running = true;
        store.insert_created("host-1", &created, None);
        let mut full = list(vec![created.clone(), a1], "remote", false);
        full.next_cursor = Some("cursor-filtered".to_owned());
        full.workspaces = vec![workspace_counts("/work/a", "agent-a", 2, 1, 99)];
        store.apply_page(token, "host-1", &full, &HashMap::new(), &agents, false);
        assert_eq!(
            workspace_totals(&store),
            vec![("/work/a".to_owned(), 2, 1)],
            "the filtered full page already counts the local agent-a row"
        );

        let more = store.begin_load_more("host-1").expect("load more");
        let mut a2 = summary("a2", "/work/a", 5, false);
        a2.instance_id = "agent-a".into();
        let mut append = list(vec![a2], "remote", true);
        append.workspaces = vec![workspace_counts("/work/a", "agent-a", 3, 1, 99)];
        store.apply_page(more, "host-1", &append, &HashMap::new(), &agents, true);

        assert_eq!(sorted_row_ids(&store), ["a1", "a2", "created"]);
        assert_eq!(
            workspace_totals(&store),
            vec![("/work/a".to_owned(), 3, 1)],
            "a filtered append merges the full filtered catalog and must not re-fold the local row"
        );

        // Clearing the Agent filter reprojects the Host-level catalog; the
        // other Agent's workspace and the filtered counts must both survive.
        assert!(store.set_agent_filter(None));
        assert_eq!(
            workspace_totals(&store),
            vec![("/work/a".to_owned(), 3, 1), ("/work/b".to_owned(), 1, 0),],
            "the merged Host catalog keeps both Agents' workspaces after the filtered append"
        );
    }

    #[test]
    fn bp158_query_scoped_append_after_full_page_with_local_row_keeps_counts() {
        let mut store = SessionListStore::default();
        assert!(store.set_query("report"));
        let token = store.begin_load("host");
        let mut created = summary("created", "/work/shared", 99, false);
        created.title = "report created".into();
        created.running = true;
        store.insert_created("host", &created, None);
        let mut hit1 = summary("hit-1", "/work/shared", 10, false);
        hit1.title = "report older".into();

        // The query full-page snapshot includes the matching local row and
        // reports query-hit workspace totals that already count it.
        let mut full = list(vec![created.clone(), hit1], "remote", false);
        full.next_cursor = Some("cursor-query".to_owned());
        full.workspaces = vec![workspace_counts("/work/shared", "agent", 2, 1, 99)];
        store.apply_page(token, "host", &full, &HashMap::new(), &[], false);
        assert_eq!(
            workspace_totals(&store),
            vec![("/work/shared".to_owned(), 2, 1)],
            "the query full page already counts the matching local row"
        );

        let more = store.begin_load_more("host").expect("load more");
        let mut hit2 = summary("hit-2", "/work/shared", 5, false);
        hit2.title = "report oldest".into();
        let mut append = list(vec![hit2], "remote", true);
        append.workspaces = vec![workspace_counts("/work/shared", "agent", 3, 1, 99)];
        store.apply_page(more, "host", &append, &HashMap::new(), &[], true);

        assert_eq!(sorted_row_ids(&store), ["created", "hit-1", "hit-2"]);
        assert_eq!(
            workspace_totals(&store),
            vec![("/work/shared".to_owned(), 3, 1)],
            "a query-scoped append must not re-fold a pre-append local row"
        );
    }

    #[test]
    fn bp158_stale_full_page_then_current_append_catalog_does_not_recount_local_row() {
        let mut store = SessionListStore::default();
        let token = store.begin_load("host");
        let mut created = summary("created", "/work/shared", 99, false);
        created.running = true;
        store.insert_created("host", &created, None);

        // The full-page snapshot predates the create: it omits the local row
        // and its catalog, so the local row is folded once over the stale page.
        let mut stale = list(
            vec![summary("old", "/work/shared", 10, false)],
            "remote",
            false,
        );
        stale.next_cursor = Some("cursor-stale".to_owned());
        stale.workspaces = vec![workspace_counts("/work/shared", "agent", 1, 0, 10)];
        store.apply_page(token, "host", &stale, &HashMap::new(), &[], false);
        assert_eq!(sorted_row_ids(&store), ["created", "old"]);
        assert_eq!(
            workspace_totals(&store),
            vec![("/work/shared".to_owned(), 2, 1)],
            "the stale page keeps the local row and adds its workspace contribution once"
        );

        // The next accepted append catalog describes current inventory and
        // already counts the pre-append local row, while its older page rows
        // still omit it.
        let more = store.begin_load_more("host").expect("load more");
        let mut append = list(
            vec![summary("older", "/work/shared", 5, false)],
            "remote",
            true,
        );
        append.workspaces = vec![workspace_counts("/work/shared", "agent", 3, 1, 99)];
        store.apply_page(more, "host", &append, &HashMap::new(), &[], true);
        assert_eq!(sorted_row_ids(&store), ["created", "old", "older"]);
        assert_eq!(
            workspace_totals(&store),
            vec![("/work/shared".to_owned(), 3, 1)],
            "an append catalog that already counts the pre-append local row must not add it again"
        );
    }
}
