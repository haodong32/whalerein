//! Session list store: Host-scoped inventory, filtering and workspace grouping.

use crate::api::SessionList;

use crate::app_state::error::AppError;
use crate::app_state::policy::{project_session_list, suggested_create_cwd};
use crate::app_state::snapshot::{LoadStatus, SessionListSnapshot, SessionRow};

#[derive(Default)]
pub(crate) struct SessionListStore {
    revision: u64,
    load_generation: u64,
    host_id: String,
    status: LoadStatus,
    error: Option<AppError>,
    rows: Vec<SessionRow>,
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

    pub(crate) fn begin_load(&mut self, host_id: &str) -> u64 {
        self.load_generation = self.load_generation.wrapping_add(1);
        if self.host_id != host_id {
            self.rows.clear();
            self.error = None;
            self.showing_cached = false;
            self.complete = false;
            self.host_id = host_id.to_owned();
        }
        self.status = LoadStatus::Loading;
        self.error = None;
        self.bump();
        self.load_generation
    }

    pub(crate) fn apply(&mut self, generation: u64, host_id: &str, list: &SessionList) {
        if generation != self.load_generation {
            return;
        }
        if self.host_id != host_id {
            self.host_id = host_id.to_owned();
        }
        self.rows = list
            .sessions
            .iter()
            .map(|summary| SessionRow::from_summary(host_id, summary))
            .collect();
        self.showing_cached = matches!(list.source.as_str(), "cache" | "mixed");
        self.complete = list.complete;
        self.error = None;
        self.status = LoadStatus::Ready;
        self.bump();
    }

    pub(crate) fn fail(&mut self, generation: u64, error: AppError) {
        if generation != self.load_generation {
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
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.status, LoadStatus::Ready);
        assert_eq!(snapshot.rows.len(), 2);
        assert_eq!(snapshot.rows[0].session_id, "b");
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
    fn a_new_host_drops_the_previous_rows_and_ignores_stale_results() {
        let mut store = SessionListStore::default();
        let gen_a = store.begin_load("host-a");
        store.apply(
            gen_a,
            "host-a",
            &list(vec![summary("a", "/w", 1, false)], "remote"),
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
        );
        store.fail(gen_a, AppError::from_code("host_offline"));
        assert_eq!(store.snapshot().host_id, "host-b");
        assert!(store.snapshot().rows.is_empty());
        assert_eq!(store.snapshot().status, LoadStatus::Loading);

        store.apply(
            gen_b,
            "host-b",
            &list(vec![summary("b", "/w", 3, false)], "remote"),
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
}
