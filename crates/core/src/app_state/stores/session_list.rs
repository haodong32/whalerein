//! Session list store: Host-scoped inventory, filtering and workspace grouping.

use std::collections::HashMap;

use crate::api::SessionList;

use crate::app_state::error::AppError;
use crate::app_state::policy::{project_session_list, suggested_create_cwd};
use crate::app_state::snapshot::{LoadStatus, SessionListSnapshot, SessionRow, SessionStatus};
use crate::app_state::stores::op_fence::{OpFence, OpToken};

#[derive(Default)]
pub(crate) struct SessionListStore {
    revision: u64,
    load: OpFence,
    host_id: String,
    status: LoadStatus,
    error: Option<AppError>,
    rows: Vec<SessionRow>,
    seen_at: HashMap<String, i64>,
    query: String,
    shows_archived: bool,
    showing_cached: bool,
    complete: bool,
}

impl SessionListStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn snapshot(&self) -> SessionListSnapshot {
        let (rows, groups, archived_count) =
            project_session_list(&self.rows, &self.query, self.shows_archived);
        let suggested_create_cwd = suggested_create_cwd(&groups);
        SessionListSnapshot {
            revision: self.revision,
            host_id: self.host_id.clone(),
            status: self.status,
            error: self.error.clone(),
            rows,
            groups,
            showing_cached: self.showing_cached,
            complete: self.complete,
            query: self.query.clone(),
            shows_archived: self.shows_archived,
            archived_count,
            suggested_create_cwd,
        }
    }

    /// Resolve one row from the Host-scoped inventory regardless of the
    /// switcher's current search or archived visibility filters.
    pub(crate) fn row(&self, host_id: &str, session_id: &str) -> Option<&SessionRow> {
        self.rows
            .iter()
            .find(|row| row.host_id == host_id && row.session_id == session_id)
    }

    pub(crate) fn begin_load(&mut self, host_id: &str) -> OpToken {
        let token = self.load.begin();
        if self.host_id != host_id {
            self.rows.clear();
            self.seen_at.clear();
            self.error = None;
            self.showing_cached = false;
            self.complete = false;
            self.host_id = host_id.to_owned();
        }
        self.status = LoadStatus::Loading;
        self.error = None;
        self.bump();
        token
    }

    /// Drop every identity-scoped row and fence in-flight loads so a result
    /// from the previous account cannot populate the next account's list.
    pub(crate) fn reset_identity(&mut self) {
        self.load.invalidate();
        self.host_id.clear();
        self.status = LoadStatus::Idle;
        self.error = None;
        self.rows.clear();
        self.seen_at.clear();
        self.showing_cached = false;
        self.complete = false;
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
        if self.rows.len() != before {
            self.bump();
        }
    }

    pub(crate) fn apply(
        &mut self,
        token: OpToken,
        host_id: &str,
        list: &SessionList,
        persisted_seen: &HashMap<String, i64>,
    ) {
        if !self.load.accepts(token) {
            return;
        }
        if self.host_id != host_id {
            self.host_id = host_id.to_owned();
            self.seen_at.clear();
        }
        for (session_id, &seen_at) in persisted_seen {
            if seen_at > 0 {
                let entry = self.seen_at.entry(session_id.clone()).or_insert(0);
                *entry = (*entry).max(seen_at);
            }
        }
        let incoming: Vec<SessionRow> = list
            .sessions
            .iter()
            .map(|summary| {
                // First time this store sees a session without a persisted
                // watermark, baseline it to `updated_at_unix_ms` so cold start
                // does not flood historical sessions as unread.
                let seen_at = *self
                    .seen_at
                    .entry(summary.session_id.clone())
                    .or_insert(summary.updated_at_unix_ms);
                SessionRow::from_summary(host_id, summary, seen_at)
            })
            .collect();
        if list.complete || self.rows.is_empty() {
            // Only a complete listing proves that rows absent from it were
            // deleted. An incomplete aggregate must retain the inventory from
            // unavailable sources so offline Agents do not make sessions vanish.
            self.rows = incoming;
        } else {
            for row in incoming {
                if let Some(existing) = self.rows.iter_mut().find(|current| {
                    current.host_id == row.host_id && current.session_id == row.session_id
                }) {
                    *existing = row;
                } else {
                    self.rows.push(row);
                }
            }
        }
        self.showing_cached = matches!(list.source.as_str(), "cache" | "mixed");
        self.complete = list.complete;
        self.error = None;
        self.status = LoadStatus::Ready;
        self.bump();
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
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.host_id == host_id && row.session_id == session_id)
        {
            // A conversation without a loaded QueueView cannot certify that the
            // Host's queued-prompt count is zero; keep the last known count
            // until the queue is actually read.
            let queued_prompts = queued_prompts.unwrap_or(row.queued_prompts);
            let next_status = crate::app_state::policy::session_status(
                needs_confirmation,
                running,
                queued_prompts,
                row.updated_at_unix_ms,
                seen_at,
            );
            if row.running != running
                || row.queued_prompts != queued_prompts
                || row.status != next_status
            {
                row.running = running;
                row.queued_prompts = queued_prompts;
                row.status = next_status;
                self.bump();
            }
        }
    }

    pub(crate) fn fail(&mut self, token: OpToken, error: AppError) {
        if !self.load.accepts(token) {
            return;
        }
        self.status = LoadStatus::Failed;
        self.error = Some(error);
        self.bump();
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        if self.query != query {
            self.query = query.to_owned();
            self.bump();
        }
    }

    pub(crate) fn set_shows_archived(&mut self, shows: bool) {
        if self.shows_archived != shows {
            self.shows_archived = shows;
            self.bump();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{SessionList, SessionSummary};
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

    fn list(sessions: Vec<SessionSummary>, source: &str) -> SessionList {
        SessionList {
            sessions,
            source: source.into(),
            complete: true,
        }
    }

    #[test]
    fn load_applies_rows_and_grouping() {
        let mut store = SessionListStore::default();
        let gen = store.begin_load("host");
        assert_eq!(store.snapshot().status, LoadStatus::Loading);
        store.apply(
            gen,
            "host",
            &list(
                vec![
                    summary("a", "/work/one", 10, false),
                    summary("b", "/work/two", 20, false),
                ],
                "remote",
            ),
            &HashMap::new(),
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.status, LoadStatus::Ready);
        assert_eq!(snapshot.rows.len(), 2);
        assert_eq!(snapshot.rows[0].session_id, "b");
        assert_eq!(snapshot.rows[0].status, SessionStatus::Idle);
        assert_eq!(snapshot.groups.len(), 2);
        assert!(!snapshot.showing_cached);
    }

    #[test]
    fn cached_lists_are_marked_and_failures_keep_rows() {
        let mut store = SessionListStore::default();
        let gen = store.begin_load("host");
        store.apply(
            gen,
            "host",
            &list(vec![summary("a", "/w", 1, false)], "cache"),
            &HashMap::new(),
        );
        assert!(store.snapshot().showing_cached);
        let fail_gen = store.begin_load("host");
        store.fail(fail_gen, AppError::from_code("host_offline"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.status, LoadStatus::Failed);
        assert_eq!(snapshot.rows.len(), 1);
        assert!(snapshot.showing_cached);
    }

    #[test]
    fn an_incomplete_listing_keeps_rows_from_missing_sources() {
        let mut store = SessionListStore::default();
        let complete = store.begin_load("host");
        store.apply(
            complete,
            "host",
            &list(
                vec![
                    summary("a", "/work/one", 10, false),
                    summary("b", "/work/two", 20, false),
                ],
                "remote",
            ),
            &HashMap::new(),
        );

        // Another Agent is unavailable, so this Host listing contains only
        // one source and is explicitly incomplete.
        let partial = store.begin_load("host");
        let mut incomplete = list(vec![summary("a", "/work/one", 30, false)], "remote");
        incomplete.complete = false;
        store.apply(partial, "host", &incomplete, &HashMap::new());

        let snapshot = store.snapshot();
        assert!(!snapshot.complete);
        assert_eq!(snapshot.rows.len(), 2);
        assert_eq!(
            snapshot
                .rows
                .iter()
                .map(|row| row.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(snapshot.rows[0].updated_at_unix_ms, 30);

        // Only a complete listing may prove that the absent row was deleted.
        let complete = store.begin_load("host");
        store.apply(
            complete,
            "host",
            &list(vec![summary("a", "/work/one", 30, false)], "remote"),
            &HashMap::new(),
        );
        let snapshot = store.snapshot();
        assert!(snapshot.complete);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0].session_id, "a");
    }

    #[test]
    fn a_new_host_drops_the_previous_rows_and_ignores_stale_results() {
        let mut store = SessionListStore::default();
        let gen_a = store.begin_load("host-a");
        store.apply(
            gen_a,
            "host-a",
            &list(vec![summary("a", "/w", 1, false)], "remote"),
            &HashMap::new(),
        );
        let gen_b = store.begin_load("host-b");
        let snapshot = store.snapshot();
        assert_eq!(snapshot.host_id, "host-b");
        assert!(snapshot.rows.is_empty());
        assert_eq!(snapshot.status, LoadStatus::Loading);

        // A late result or failure from host-a must not overwrite host-b.
        store.apply(
            gen_a,
            "host-a",
            &list(vec![summary("stale", "/w", 2, false)], "remote"),
            &HashMap::new(),
        );
        store.fail(gen_a, AppError::from_code("host_offline"));
        assert_eq!(store.snapshot().host_id, "host-b");
        assert!(store.snapshot().rows.is_empty());
        assert_eq!(store.snapshot().status, LoadStatus::Loading);

        store.apply(
            gen_b,
            "host-b",
            &list(vec![summary("b", "/w", 3, false)], "remote"),
            &HashMap::new(),
        );
        assert_eq!(store.snapshot().host_id, "host-b");
        assert_eq!(store.snapshot().rows.len(), 1);
        assert_eq!(store.snapshot().rows[0].session_id, "b");
    }

    #[test]
    fn query_and_archive_toggles_bump_only_once() {
        let mut store = SessionListStore::default();
        let gen = store.begin_load("host");
        store.apply(
            gen,
            "host",
            &list(vec![summary("a", "/w", 1, true)], "remote"),
            &HashMap::new(),
        );
        let revision = store.revision();
        store.set_query("a");
        store.set_query("a");
        assert_eq!(store.revision(), revision + 1);
        store.set_shows_archived(true);
        store.set_shows_archived(true);
        assert_eq!(store.revision(), revision + 2);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.archived_count, 1);
        assert_eq!(snapshot.query, "a");
        assert!(snapshot.shows_archived);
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

        let gen = store.begin_load("host");
        store.apply(
            gen,
            "host",
            &list(vec![confirm, running, queued, unread, idle], "remote"),
            &persisted_seen,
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
}
