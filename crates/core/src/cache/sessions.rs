//! Cached session rows, the derived Agent index, and session-scoped helpers.
//!
//! The sealed session summary is the authenticated attribution; the plaintext
//! `agent_id` column is a derived lookup index only.

use super::*;
use crate::api::SessionSummary;
use crate::session::SessionKey;
use rusqlite::{params, OptionalExtension};

const SESSION_AGENTS_BACKFILLED_KEY: &str = "session_agents_backfilled";
/// `(session_id, agent_id, sealed summary, updated_at_unix_ms)` for one row.
type SealedSession = (String, String, Vec<u8>, i64);

impl Cache {
    /// Fill the derived, unauthenticated `agent_id` index for session rows
    /// written before schema 5, exactly once.
    ///
    /// The sealed summary remains the authenticated attribution; the index is
    /// only copied from it. Summaries remain sealed; only rows whose index is
    /// not yet materialized are decrypted, and rows whose summary has no Agent
    /// or cannot be read stay unmapped. A `session_agents_backfilled` marker
    /// written in the same transaction as the index rows makes this crash-safe
    /// and prevents corrupt or intentionally empty rows from being retried on
    /// every open. Runs after key verification so an unreadable legacy cache is
    /// rejected before any payload is touched.
    pub(super) fn backfill_session_agents(&self) -> Result<(), CacheError> {
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let already_backfilled: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                params![SESSION_AGENTS_BACKFILLED_KEY],
                |row| row.get(0),
            )
            .optional()?;
        if already_backfilled.is_some() {
            return Ok(());
        }
        let mut updates = Vec::new();
        {
            let mut statement =
                tx.prepare("SELECT host_id, session_id, summary FROM sessions WHERE agent_id=''")?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            for row in rows {
                let (host_id, session_id, blob) = row?;
                let key = SessionKey {
                    host_id,
                    session_id,
                };
                // An unreadable or corrupt legacy summary must not brick the
                // whole cache during upgrade: leave its mapping empty and let
                // it surface as corrupt only when that session is actually
                // read. The marker still closes the one-time backfill.
                let Ok(bytes) = self.open_blob(&session_aad(&key), &blob) else {
                    continue;
                };
                let Ok(session) = serde_json::from_slice::<SessionSummary>(&bytes) else {
                    continue;
                };
                if !session.instance_id.is_empty() {
                    updates.push((session.instance_id, key.host_id, key.session_id));
                }
            }
        }
        for (agent_id, host_id, session_id) in updates {
            tx.execute(
                "UPDATE sessions SET agent_id=?1
                  WHERE host_id=?2 AND session_id=?3 AND agent_id=''",
                params![agent_id, host_id, session_id],
            )?;
        }
        tx.execute(
            "INSERT INTO meta(key,value) VALUES(?1,'1')
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![SESSION_AGENTS_BACKFILLED_KEY],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Upsert session summaries produced by a completed host query.
    /// Refresh remote summaries without advancing the locally applied cursor.
    pub fn put_sessions(
        &self,
        host_id: &str,
        sessions: &[SessionSummary],
        source: &str,
        complete: bool,
    ) -> Result<(), CacheError> {
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A partial upsert preserves an authenticated mapping when the incoming
        // summary omits the Agent: only the existing sealed summary may supply
        // it. The plaintext `agent_id` column is a derived index and is never
        // promoted back into the sealed attribution.
        let mut normalized = Vec::with_capacity(sessions.len());
        for session in sessions {
            let mut session = session.clone();
            if session.instance_id.is_empty() {
                let existing: Option<Vec<u8>> = tx
                    .query_row(
                        "SELECT summary FROM sessions WHERE host_id=?1 AND session_id=?2",
                        params![host_id, session.session_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(blob) = existing {
                    let key = SessionKey {
                        host_id: host_id.to_owned(),
                        session_id: session.session_id.clone(),
                    };
                    if let Ok(previous) = self.session_summary(&key, &blob) {
                        if !previous.instance_id.is_empty() {
                            session.instance_id = previous.instance_id;
                        }
                    }
                }
            }
            normalized.push(session);
        }
        let sealed = self.sealed_sessions(host_id, &normalized)?;
        let host_baseline: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seen_updated_at_unix_ms), 0)
             FROM sessions
             WHERE host_id = ?1 AND seen_updated_at_unix_ms > 0",
            params![host_id],
            |row| row.get(0),
        )?;
        let now = crate::util::now_unix_ms();
        for (id, agent_id, body, session_updated_at) in sealed {
            let initial_seen_at = if host_baseline > 0 && session_updated_at > host_baseline {
                host_baseline
            } else {
                session_updated_at
            };
            tx.execute(
                "INSERT INTO sessions(host_id, session_id, summary, complete, source, updated_at_unix_ms, seen_updated_at_unix_ms, agent_id)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(host_id,session_id) DO UPDATE SET
                   summary=excluded.summary,
                   complete=excluded.complete,
                   source=excluded.source,
                   updated_at_unix_ms=excluded.updated_at_unix_ms,
                   agent_id=CASE WHEN excluded.agent_id <> '' THEN excluded.agent_id ELSE sessions.agent_id END",
                params![
                    host_id,
                    id,
                    body,
                    complete as i64,
                    source,
                    now,
                    initial_seen_at,
                    agent_id
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace the complete cached session list for one Host.
    ///
    /// A completed remote listing is authoritative: sessions the source no
    /// longer reports (deleted or otherwise filtered) must disappear from the
    /// offline view instead of lingering as stale rows. Archived Sessions are
    /// still reported by the source, with `archived` set, so they stay cached
    /// for the archived view.
    pub fn replace_sessions(
        &self,
        host_id: &str,
        sessions: &[SessionSummary],
        source: &str,
        complete: bool,
    ) -> Result<(), CacheError> {
        self.replace_sessions_for(host_id, None, sessions, source, complete)
    }

    pub fn replace_sessions_for(
        &self,
        host_id: &str,
        agent_id: Option<&str>,
        sessions: &[SessionSummary],
        source: &str,
        complete: bool,
    ) -> Result<(), CacheError> {
        self.replace_sessions_inner(host_id, agent_id, sessions, source, complete, false)
    }

    /// Replace the complete cached session list for one Host or Agent while
    /// keeping cached archived rows the listing did not describe.
    ///
    /// An archive-hidden listing omits archived Sessions, so it cannot prove
    /// they were removed. Those rows stay cached for the offline archived view;
    /// every other row in scope is replaced by `sessions`.
    pub fn replace_sessions_preserving_archived(
        &self,
        host_id: &str,
        agent_id: Option<&str>,
        sessions: &[SessionSummary],
        source: &str,
        complete: bool,
    ) -> Result<(), CacheError> {
        self.replace_sessions_inner(host_id, agent_id, sessions, source, complete, true)
    }

    fn replace_sessions_inner(
        &self,
        host_id: &str,
        agent_id: Option<&str>,
        sessions: &[SessionSummary],
        source: &str,
        complete: bool,
        preserve_archived: bool,
    ) -> Result<(), CacheError> {
        let sealed = self.sealed_sessions(host_id, sessions)?;
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous_seen = read_seen_marks(&tx, host_id)?;
        let previous_agents = read_session_agents(&tx, host_id)?;
        let previous = if preserve_archived || agent_id.is_some() {
            self.read_sessions(&tx, host_id)?
        } else {
            Vec::new()
        };
        let incoming: std::collections::HashSet<&str> = sessions
            .iter()
            .map(|session| session.session_id.as_str())
            .collect();
        let keep_archived = |session: &SessionSummary| {
            preserve_archived
                && session.archived
                && agent_id.is_none_or(|agent| session.instance_id == agent)
                && !incoming.contains(session.session_id.as_str())
        };
        if agent_id.is_none() && !previous.iter().any(&keep_archived) {
            tx.execute("DELETE FROM sessions WHERE host_id=?1", params![host_id])?;
        } else {
            for existing in &previous {
                let in_scope = agent_id.is_none_or(|agent| existing.instance_id == agent);
                if in_scope && !keep_archived(existing) {
                    tx.execute(
                        "DELETE FROM sessions WHERE host_id=?1 AND session_id=?2",
                        params![host_id, existing.session_id],
                    )?;
                }
            }
        }
        let host_baseline = previous_seen.values().copied().max().unwrap_or(0);
        let now = crate::util::now_unix_ms();
        for (id, agent_id, body, session_updated_at) in sealed {
            if !agent_id.is_empty()
                && previous_agents
                    .get(&id)
                    .is_some_and(|prev| !prev.is_empty() && prev != &agent_id)
            {
                tx.execute(
                    "DELETE FROM session_models WHERE host_id=?1 AND session_id=?2",
                    params![host_id, id],
                )?;
            }
            let initial_seen_at = if host_baseline > 0 && session_updated_at > host_baseline {
                host_baseline
            } else {
                session_updated_at
            };
            let seen_at = previous_seen
                .get(&id)
                .copied()
                .filter(|seen| *seen > 0)
                .unwrap_or(initial_seen_at);
            tx.execute(
                "INSERT OR REPLACE INTO sessions(host_id, session_id, summary, complete, source, updated_at_unix_ms, seen_updated_at_unix_ms, agent_id)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    host_id,
                    id,
                    body,
                    complete as i64,
                    source,
                    now,
                    seen_at,
                    agent_id
                ],
            )?;
        }
        if complete {
            tx.execute(
                "DELETE FROM session_models
                 WHERE host_id=?1
                   AND NOT EXISTS (
                       SELECT 1 FROM sessions s
                       WHERE s.host_id = session_models.host_id
                         AND s.session_id = session_models.session_id
                   )",
                params![host_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Advance the locally seen watermark for one session so earlier activity
    /// is no longer reported as unread.
    pub fn mark_session_seen(
        &self,
        host_id: &str,
        session_id: &str,
        seen_at_unix_ms: i64,
    ) -> Result<(), CacheError> {
        if seen_at_unix_ms <= 0 {
            return Ok(());
        }
        let conn = self.conn.lock().expect("cache mutex");
        conn.execute(
            "UPDATE sessions
                SET seen_updated_at_unix_ms = MAX(seen_updated_at_unix_ms, ?3)
              WHERE host_id = ?1 AND session_id = ?2",
            params![host_id, session_id, seen_at_unix_ms],
        )?;
        Ok(())
    }

    /// Return persisted `seen_updated_at_unix_ms` watermarks for one Host.
    pub fn session_seen_marks(
        &self,
        host_id: &str,
    ) -> Result<std::collections::HashMap<String, i64>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        read_seen_marks(&conn, host_id)
    }

    /// Read the Agent owning one cached session for cache-first resolution.
    ///
    /// The sealed summary is the authenticated source of truth. The plaintext
    /// `agent_id` column is only a derived index: when the summary names an
    /// Agent, that attribution wins and a differing/empty column is repaired
    /// from the ciphertext before returning. When the summary names no Agent,
    /// the row is unmapped for attribution, but a non-empty column may still
    /// serve this cache-first resolution hint. Corrupt ciphertext returns
    /// `None` and never falls back to the column; authoritative
    /// `read_sessions`/`get_session` surface `CacheError::Corrupt`.
    pub fn cached_session_agent(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> Result<Option<String>, CacheError> {
        if host_id.is_empty() || session_id.is_empty() {
            return Ok(None);
        }
        let stored: Option<(String, Vec<u8>)> = self
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id, summary FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((column_agent, blob)) = stored else {
            return Ok(None);
        };
        let key = SessionKey {
            host_id: host_id.to_owned(),
            session_id: session_id.to_owned(),
        };
        let Ok(summary) = self.session_summary(&key, &blob) else {
            return Ok(None);
        };
        if summary.instance_id.is_empty() {
            // The sealed summary names no Agent. The row is unmapped for
            // attribution; only the derived column remains as a cache-first
            // resolution hint, never as authenticated attribution.
            return Ok((!column_agent.is_empty()).then_some(column_agent));
        }
        if column_agent == summary.instance_id {
            return Ok(Some(summary.instance_id));
        }
        // The column disagrees with the authenticated summary (including the
        // out-of-band empty-column case). Re-read and repair inside one
        // Immediate transaction so a concurrent mapping write/delete cannot
        // interleave between the read that found the mismatch and the update.
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let stored: Option<(String, Vec<u8>)> = tx
            .query_row(
                "SELECT agent_id, summary FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((column_agent, blob)) = stored else {
            return Ok(None);
        };
        let key = SessionKey {
            host_id: host_id.to_owned(),
            session_id: session_id.to_owned(),
        };
        let Ok(summary) = self.session_summary(&key, &blob) else {
            return Ok(None);
        };
        if summary.instance_id.is_empty() {
            return Ok((!column_agent.is_empty()).then_some(column_agent));
        }
        if column_agent != summary.instance_id {
            Self::heal_session_agent_column(&tx, host_id, session_id, &blob, &summary.instance_id)?;
            tx.commit()?;
        }
        Ok(Some(summary.instance_id))
    }

    fn sealed_sessions(
        &self,
        host_id: &str,
        sessions: &[SessionSummary],
    ) -> Result<Vec<SealedSession>, CacheError> {
        sessions
            .iter()
            .map(|session| {
                let key = SessionKey {
                    host_id: host_id.into(),
                    session_id: session.session_id.clone(),
                };
                let bytes = serde_json::to_vec(session).map_err(|_| CacheError::Corrupt)?;
                Ok((
                    session.session_id.clone(),
                    session.instance_id.clone(),
                    self.seal(&session_aad(&key), &bytes)?,
                    session.updated_at_unix_ms,
                ))
            })
            .collect()
    }

    pub fn load_sessions(&self, host_id: &str) -> Result<Vec<SessionSummary>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        self.read_sessions(&conn, host_id)
    }

    fn read_sessions(
        &self,
        conn: &rusqlite::Connection,
        host_id: &str,
    ) -> Result<Vec<SessionSummary>, CacheError> {
        let mut statement = conn.prepare(
            "SELECT session_id,summary,agent_id FROM sessions WHERE host_id=?1 ORDER BY session_id",
        )?;
        let rows = statement.query_map(params![host_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut sessions = Vec::new();
        let mut repairs = Vec::new();
        for row in rows {
            let (id, body, column_agent) = row?;
            let key = SessionKey {
                host_id: host_id.into(),
                session_id: id.clone(),
            };
            let session = self.session_summary(&key, &body)?;
            // The sealed summary is authoritative. Repair a divergent derived
            // index from the ciphertext; never hydrate attribution from it.
            if !session.instance_id.is_empty() && column_agent != session.instance_id {
                repairs.push((id, body, session.instance_id.clone()));
            }
            sessions.push(session);
        }
        for (session_id, blob, agent_id) in repairs {
            Self::heal_session_agent_column(conn, host_id, &session_id, &blob, &agent_id)?;
        }
        sort_sessions(&mut sessions);
        Ok(sessions)
    }
    pub fn get_session(&self, key: &SessionKey) -> Result<Option<SessionSummary>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        let stored: Option<(Vec<u8>, String)> = conn
            .query_row(
                "SELECT summary, agent_id FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![key.host_id, key.session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((blob, column_agent)) = stored else {
            return Ok(None);
        };
        let session = self.session_summary(key, &blob)?;
        if !session.instance_id.is_empty() && column_agent != session.instance_id {
            Self::heal_session_agent_column(
                &conn,
                &key.host_id,
                &key.session_id,
                &blob,
                &session.instance_id,
            )?;
        }
        Ok(Some(session))
    }
}

fn read_seen_marks(
    conn: &rusqlite::Connection,
    host_id: &str,
) -> Result<std::collections::HashMap<String, i64>, CacheError> {
    let mut statement = conn.prepare(
        "SELECT session_id, seen_updated_at_unix_ms FROM sessions WHERE host_id = ?1 AND seen_updated_at_unix_ms > 0",
    )?;
    let rows = statement.query_map(params![host_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut marks = std::collections::HashMap::new();
    for row in rows {
        let (session_id, seen_at) = row?;
        marks.insert(session_id, seen_at);
    }
    Ok(marks)
}

fn read_session_agents(
    conn: &rusqlite::Connection,
    host_id: &str,
) -> Result<std::collections::HashMap<String, String>, CacheError> {
    let mut statement = conn.prepare(
        "SELECT session_id, agent_id FROM sessions WHERE host_id = ?1 AND agent_id != ''",
    )?;
    let rows = statement.query_map(params![host_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut agents = std::collections::HashMap::new();
    for row in rows {
        let (session_id, agent_id) = row?;
        agents.insert(session_id, agent_id);
    }
    Ok(agents)
}

/// One order for remote and cached session listings: active sessions first,
/// then most recently updated, with the session identity as a deterministic
/// tie-break. Without a shared order a cache-only view would sort by identity
/// and visibly jump when the Host reconnects.
pub(crate) fn sort_sessions(sessions: &mut [SessionSummary]) {
    sessions.sort_by(|left, right| {
        let left_active = left.needs_confirmation || left.running;
        let right_active = right.needs_confirmation || right.running;
        right_active
            .cmp(&left_active)
            .then_with(|| right.updated_at_unix_ms.cmp(&left.updated_at_unix_ms))
            .then_with(|| left.session_id.cmp(&right.session_id))
    });
}

/// Last path component of a workspace path, accepting both separators.
fn workspace_name(cwd: &str) -> String {
    let trimmed = cwd.trim().trim_end_matches(['/', '\\']);
    match trimmed
        .rsplit(['/', '\\'])
        .find(|component| !component.is_empty())
    {
        Some(component) => component.to_string(),
        None => cwd.trim().to_string(),
    }
}

/// Project workspace summaries from cached sessions.
///
/// The same `cwd` on two Agents is two Workspaces. Sessions without a working
/// directory are not projects.
pub(crate) fn workspace_summaries(
    sessions: &[SessionSummary],
) -> Vec<crate::api::WorkspaceSummary> {
    use std::collections::BTreeMap;

    struct Accumulator {
        session_count: u32,
        active_count: u32,
        latest: i64,
    }

    let mut grouped: BTreeMap<(String, String), Accumulator> = BTreeMap::new();
    for session in sessions {
        let cwd = session.cwd.trim();
        if cwd.is_empty() {
            continue;
        }
        let accumulator = grouped
            .entry((session.instance_id.clone(), cwd.to_string()))
            .or_insert(Accumulator {
                session_count: 0,
                active_count: 0,
                latest: i64::MIN,
            });
        accumulator.session_count += 1;
        if session.needs_confirmation || session.running {
            accumulator.active_count += 1;
        }
        accumulator.latest = accumulator.latest.max(session.updated_at_unix_ms);
    }
    let mut summaries: Vec<crate::api::WorkspaceSummary> = grouped
        .into_iter()
        .map(
            |((instance_id, cwd), accumulator)| crate::api::WorkspaceSummary {
                name: workspace_name(&cwd),
                cwd,
                instance_id,
                session_count: accumulator.session_count,
                active_count: accumulator.active_count,
                latest_updated_at_unix_ms: accumulator.latest,
            },
        )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::test_support::*;

    #[test]
    fn session_keys_and_encryption_bind_host_and_session_identity() {
        let cache = Cache::open_in_memory([1; 32]).unwrap();
        cache
            .put_sessions("a", &[summary("x")], "source", true)
            .unwrap();
        cache
            .put_sessions("b", &[summary("y")], "source", true)
            .unwrap();
        let a = SessionKey {
            host_id: "a".into(),
            session_id: "same".into(),
        };
        let b = SessionKey {
            host_id: "b".into(),
            session_id: "same".into(),
        };
        assert_ne!(
            cache.get_session(&a).unwrap().unwrap().title,
            cache.get_session(&b).unwrap().unwrap().title
        );
        assert_eq!(cache.load_sessions("a").unwrap().len(), 1);
        cache.conn.lock().unwrap().execute("UPDATE sessions SET summary=(SELECT summary FROM sessions WHERE host_id='a') WHERE host_id='b'",[]).unwrap();
        assert!(matches!(cache.get_session(&b), Err(CacheError::Corrupt)));
    }

    #[test]
    fn a_complete_session_snapshot_replaces_removed_entries() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .replace_sessions(
                "host-1",
                &[session("session-b", 20), session("session-a", 10)],
                "remote",
                true,
            )
            .unwrap();
        assert_eq!(cache.load_sessions("host-1").unwrap().len(), 2);

        cache
            .replace_sessions("host-1", &[session("session-a", 10)], "remote", true)
            .unwrap();
        let sessions = cache.load_sessions("host-1").unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "session-a");
        assert!(cache
            .get_session(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-b".into(),
            })
            .unwrap()
            .is_none());

        // A single-summary refresh (get_session) upserts without deleting the
        // rest of the authoritative snapshot.
        cache
            .put_sessions("host-1", &[session("session-c", 5)], "remote", true)
            .unwrap();
        assert_eq!(cache.load_sessions("host-1").unwrap().len(), 2);
    }

    #[test]
    fn cached_sessions_sort_by_update_time_then_identity() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .replace_sessions(
                "host-1",
                &[
                    session("session-c", 10),
                    session("session-a", 10),
                    session("session-b", 20),
                ],
                "remote",
                true,
            )
            .unwrap();
        let ids = cache
            .load_sessions("host-1")
            .unwrap()
            .into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>();
        assert_eq!(ids, ["session-b", "session-a", "session-c"]);
    }

    #[test]
    fn archived_sessions_survive_a_cache_round_trip() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        let mut archived = session("session-archived", 5);
        archived.archived = true;
        cache
            .replace_sessions(
                "host-1",
                &[archived, session("session-live", 6)],
                "remote",
                true,
            )
            .unwrap();
        let sessions = cache.load_sessions("host-1").unwrap();
        assert_eq!(
            sessions
                .iter()
                .map(|session| (session.session_id.as_str(), session.archived))
                .collect::<Vec<_>>(),
            [("session-live", false), ("session-archived", true)]
        );
    }

    #[test]
    fn an_archive_hidden_replace_preserves_archived_rows_and_drops_removed_live_rows() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        let mut archived = session("session-archived", 5);
        archived.archived = true;
        cache
            .replace_sessions(
                "host-1",
                &[
                    archived,
                    session("session-removed", 4),
                    session("session-live", 6),
                ],
                "remote",
                true,
            )
            .unwrap();

        // The archive-hidden listing omits the archived row; replacing live
        // membership keeps that row while dropping the removed live row.
        cache
            .replace_sessions_preserving_archived(
                "host-1",
                None,
                &[session("session-live", 7)],
                "remote",
                true,
            )
            .unwrap();
        let sessions = cache.load_sessions("host-1").unwrap();
        assert_eq!(
            sessions
                .iter()
                .map(|session| (session.session_id.as_str(), session.archived))
                .collect::<Vec<_>>(),
            [("session-live", false), ("session-archived", true)]
        );

        // A row named by the listing replaces its archived copy.
        let mut now_live = session("session-archived", 8);
        now_live.archived = false;
        cache
            .replace_sessions_preserving_archived(
                "host-1",
                None,
                &[session("session-live", 7), now_live],
                "remote",
                true,
            )
            .unwrap();
        let sessions = cache.load_sessions("host-1").unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().all(|session| !session.archived));
    }

    #[test]
    fn an_archive_hidden_agent_replace_preserves_only_that_agents_archived_rows() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        let mut archived_a = session("archived-a", 5);
        archived_a.archived = true;
        archived_a.instance_id = "agent-a".into();
        let mut archived_b = session("archived-b", 5);
        archived_b.archived = true;
        archived_b.instance_id = "agent-b".into();
        let mut live_a = session("live-a", 6);
        live_a.instance_id = "agent-a".into();
        let mut live_b = session("live-b", 6);
        live_b.instance_id = "agent-b".into();
        cache
            .replace_sessions(
                "host-1",
                &[archived_a, archived_b, live_a, live_b],
                "remote",
                true,
            )
            .unwrap();

        let mut refreshed_a = session("live-a", 7);
        refreshed_a.instance_id = "agent-a".into();
        cache
            .replace_sessions_preserving_archived(
                "host-1",
                Some("agent-a"),
                &[refreshed_a],
                "remote",
                true,
            )
            .unwrap();
        let sessions = cache.load_sessions("host-1").unwrap();
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["live-a", "live-b", "archived-a", "archived-b"]
        );
    }

    #[test]
    fn schema_three_session_rows_are_discarded_for_the_archived_field() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite3");
        {
            let cache = Cache::open(&path, [7; 32]).unwrap();
            cache
                .put_sessions("host-1", &[session("session-old", 1)], "remote", true)
                .unwrap();
            cache
                .conn
                .lock()
                .unwrap()
                .execute("UPDATE meta SET value='3' WHERE key='schema_version'", [])
                .unwrap();
        }
        let cache = Cache::open(&path, [7; 32]).unwrap();
        assert!(cache.load_sessions("host-1").unwrap().is_empty());
    }

    #[test]
    fn replacement_is_scoped_to_one_host() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .replace_sessions("host-1", &[session("session-1", 1)], "remote", true)
            .unwrap();
        cache
            .replace_sessions("host-2", &[session("session-2", 1)], "remote", true)
            .unwrap();
        cache
            .replace_sessions("host-1", &[], "remote", true)
            .unwrap();
        assert!(cache.load_sessions("host-1").unwrap().is_empty());
        assert_eq!(cache.load_sessions("host-2").unwrap().len(), 1);
    }

    #[test]
    fn session_agent_mapping_round_trips_and_partial_upserts_keep_known_agent() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        let known = agent_session("session-1", 1, "agent-a");
        cache
            .put_sessions("host-1", std::slice::from_ref(&known), "remote", true)
            .unwrap();
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-1")
                .unwrap()
                .as_deref(),
            Some("agent-a")
        );
        assert_eq!(
            cache.cached_session_agent("host-1", "missing").unwrap(),
            None
        );
        assert_eq!(
            cache.cached_session_agent("missing", "session-1").unwrap(),
            None
        );
        assert_eq!(cache.cached_session_agent("", "").unwrap(), None);

        // A partial refresh whose summary omits the Agent must not clobber the
        // known persisted mapping. The sealed summary itself is updated.
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 2, "")],
                "remote",
                true,
            )
            .unwrap();
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-1")
                .unwrap()
                .as_deref(),
            Some("agent-a")
        );
        assert_eq!(
            cache
                .get_session(&SessionKey {
                    host_id: "host-1".into(),
                    session_id: "session-1".into(),
                })
                .unwrap()
                .unwrap()
                .updated_at_unix_ms,
            2
        );

        // A partial refresh that names a new Agent updates the mapping.
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 3, "agent-b")],
                "remote",
                true,
            )
            .unwrap();
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-1")
                .unwrap()
                .as_deref(),
            Some("agent-b")
        );

        // An authoritative replacement may clear the mapping when the summary
        // has no Agent, and may reassign it when the summary names another.
        cache
            .replace_sessions("host-1", &[session("session-1", 4)], "remote", true)
            .unwrap();
        assert_eq!(
            cache.cached_session_agent("host-1", "session-1").unwrap(),
            None
        );
        cache
            .replace_sessions(
                "host-1",
                &[agent_session("session-1", 5, "agent-c")],
                "remote",
                true,
            )
            .unwrap();
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-1")
                .unwrap()
                .as_deref(),
            Some("agent-c")
        );
    }

    #[test]
    fn partial_upsert_preserves_authenticated_mapping_and_ignores_index_tampering() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 1, "agent-a")],
                "remote",
                true,
            )
            .unwrap();
        let mut partial = session("session-1", 2);
        partial.title = "Renamed".into();
        assert!(partial.instance_id.is_empty());
        cache
            .put_sessions("host-1", &[partial], "remote", true)
            .unwrap();

        let stored: String = cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "agent-a");
        let single = cache
            .get_session(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-1".into(),
            })
            .unwrap()
            .expect("session");
        assert_eq!(single.instance_id, "agent-a");
        assert_eq!(single.title, "Renamed");
        assert_eq!(single.updated_at_unix_ms, 2);
        let listed = cache.load_sessions("host-1").unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].instance_id, "agent-a");
        assert_eq!(listed[0].title, "Renamed");

        // The derived column is tampered while the sealed summary names Agent
        // A. A partial refresh with no Agent must recover the mapping from the
        // authenticated summary and repair the column; it must never reverse
        // the flow by promoting the column into the summary.
        cache
            .conn
            .lock()
            .expect("cache mutex")
            .execute(
                "UPDATE sessions SET agent_id='agent-tampered' WHERE host_id='host-1' AND session_id='session-1'",
                [],
            )
            .unwrap();
        let partial = session("session-1", 3);
        assert!(partial.instance_id.is_empty());
        cache
            .put_sessions("host-1", &[partial], "remote", true)
            .unwrap();
        let stored: String = cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "agent-a");
        let single = cache
            .get_session(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-1".into(),
            })
            .unwrap()
            .expect("session");
        assert_eq!(single.instance_id, "agent-a");
        assert_eq!(single.updated_at_unix_ms, 3);

        // The reverse case: the sealed summary names no Agent while the
        // derived column is non-empty. The row stays unmapped for attribution
        // (and a partial refresh must not promote the column into the summary);
        // the column survives only as a cache-first resolution hint.
        cache
            .put_sessions("host-1", &[session("session-empty", 4)], "remote", true)
            .unwrap();
        cache
            .conn
            .lock()
            .expect("cache mutex")
            .execute(
                "UPDATE sessions SET agent_id='agent-hint' WHERE host_id='host-1' AND session_id='session-empty'",
                [],
            )
            .unwrap();
        cache
            .put_sessions("host-1", &[session("session-empty", 5)], "remote", true)
            .unwrap();
        let empty = cache
            .get_session(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-empty".into(),
            })
            .unwrap()
            .expect("session");
        assert!(
            empty.instance_id.is_empty(),
            "a partial refresh must not promote the derived column into sealed attribution"
        );
        let empty = cache
            .load_sessions("host-1")
            .unwrap()
            .into_iter()
            .find(|session| session.session_id == "session-empty")
            .expect("session-empty");
        assert!(empty.instance_id.is_empty());
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-empty")
                .unwrap()
                .as_deref(),
            Some("agent-hint"),
            "a non-empty derived column may still serve cache-first resolution when the summary names no Agent"
        );
        let stored: String = cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-empty'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "agent-hint");
    }

    #[test]
    fn sealed_summary_scopes_replacement_and_repairs_a_divergent_column() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .put_sessions(
                "host-1",
                &[
                    agent_session("row-a", 1, "agent-a"),
                    agent_session("row-b", 2, "agent-b"),
                ],
                "remote",
                true,
            )
            .unwrap();
        {
            let conn = cache.conn.lock().expect("cache mutex");
            conn.execute(
                "UPDATE sessions SET agent_id='agent-b' WHERE host_id='host-1' AND session_id='row-a'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE sessions SET agent_id='agent-a' WHERE host_id='host-1' AND session_id='row-b'",
                [],
            )
            .unwrap();
        }

        let listed = cache.load_sessions("host-1").unwrap();
        let agent_of = |id: &str| {
            listed
                .iter()
                .find(|session| session.session_id == id)
                .map(|session| session.instance_id.as_str())
        };
        assert_eq!(
            agent_of("row-a"),
            Some("agent-a"),
            "the sealed summary attribution must win over a tampered column"
        );
        assert_eq!(agent_of("row-b"), Some("agent-b"));
        let stored_agents: Vec<(String, String)> = {
            let conn = cache.conn.lock().expect("cache mutex");
            let mut statement = conn
                .prepare("SELECT session_id, agent_id FROM sessions WHERE host_id='host-1' ORDER BY session_id")
                .unwrap();
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap();
            rows.collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(
            stored_agents,
            vec![
                ("row-a".to_owned(), "agent-a".to_owned()),
                ("row-b".to_owned(), "agent-b".to_owned())
            ],
            "reading must repair the derived column from the sealed attribution"
        );
        // Tamper again and read one row: get_session also repairs the column.
        {
            let conn = cache.conn.lock().expect("cache mutex");
            conn.execute(
                "UPDATE sessions SET agent_id='agent-b' WHERE host_id='host-1' AND session_id='row-a'",
                [],
            )
            .unwrap();
        }
        assert_eq!(
            cache
                .get_session(&SessionKey {
                    host_id: "host-1".into(),
                    session_id: "row-a".into(),
                })
                .unwrap()
                .unwrap()
                .instance_id,
            "agent-a"
        );
        let repaired: String = cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='row-a'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(repaired, "agent-a");

        // Tamper the columns again before scoped replacement: the previous
        // read must scope by the sealed summary and remove row-a (Agent A),
        // retaining row-b (Agent B), then repair both columns.
        {
            let conn = cache.conn.lock().expect("cache mutex");
            conn.execute(
                "UPDATE sessions SET agent_id='agent-b' WHERE host_id='host-1' AND session_id='row-a'",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE sessions SET agent_id='agent-a' WHERE host_id='host-1' AND session_id='row-b'",
                [],
            )
            .unwrap();
        }
        cache
            .replace_sessions_for(
                "host-1",
                Some("agent-a"),
                &[agent_session("new-a", 3, "agent-a")],
                "remote",
                true,
            )
            .unwrap();
        let after = cache.load_sessions("host-1").unwrap();
        assert_eq!(
            after
                .iter()
                .find(|session| session.session_id == "row-a")
                .map(|session| session.instance_id.as_str()),
            None,
            "a scoped Agent-A replacement must remove the row whose sealed summary names Agent A"
        );
        assert_eq!(
            after
                .iter()
                .find(|session| session.session_id == "row-b")
                .map(|session| session.instance_id.as_str()),
            Some("agent-b"),
            "a scoped Agent-A replacement must retain the row whose sealed summary names Agent B"
        );
        assert_eq!(
            after
                .iter()
                .find(|session| session.session_id == "new-a")
                .map(|session| session.instance_id.as_str()),
            Some("agent-a")
        );
    }

    #[test]
    fn tampered_agent_index_is_repaired_from_sealed_attribution() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .put_sessions(
                "host-1",
                &[
                    agent_session("session-1", 1, "agent-a"),
                    session("session-empty", 2),
                    agent_session("session-corrupt", 3, "agent-c"),
                ],
                "remote",
                true,
            )
            .unwrap();
        let session_key = |session_id: &str| SessionKey {
            host_id: "host-1".into(),
            session_id: session_id.into(),
        };

        tamper_session_agent(&cache, "host-1", "session-1", "agent-evil");
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-1")
                .unwrap()
                .as_deref(),
            Some("agent-a"),
            "cache-first resolution must return the sealed attribution, not the tampered index"
        );
        assert_eq!(raw_session_agent(&cache, "host-1", "session-1"), "agent-a");

        tamper_session_agent(&cache, "host-1", "session-1", "agent-evil");
        assert_eq!(
            cache
                .get_session(&session_key("session-1"))
                .unwrap()
                .unwrap()
                .instance_id,
            "agent-a"
        );
        assert_eq!(raw_session_agent(&cache, "host-1", "session-1"), "agent-a");

        tamper_session_agent(&cache, "host-1", "session-1", "agent-evil");
        let listed = cache.load_sessions("host-1").unwrap();
        assert_eq!(
            listed
                .iter()
                .find(|session| session.session_id == "session-1")
                .map(|session| session.instance_id.as_str()),
            Some("agent-a")
        );
        assert_eq!(raw_session_agent(&cache, "host-1", "session-1"), "agent-a");

        // Summary names no Agent: attribution stays empty even if the derived
        // column is tampered; only cache-first resolution may see the hint.
        tamper_session_agent(&cache, "host-1", "session-empty", "agent-ghost");
        assert!(cache
            .get_session(&session_key("session-empty"))
            .unwrap()
            .unwrap()
            .instance_id
            .is_empty());
        assert!(cache
            .load_sessions("host-1")
            .unwrap()
            .iter()
            .find(|session| session.session_id == "session-empty")
            .unwrap()
            .instance_id
            .is_empty());
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-empty")
                .unwrap()
                .as_deref(),
            Some("agent-ghost"),
            "a column hint may serve cache-first resolution only when the summary names no Agent"
        );
        assert_eq!(
            raw_session_agent(&cache, "host-1", "session-empty"),
            "agent-ghost",
            "an Agent-less summary is not authority to clear the derived hint"
        );

        // Corrupt ciphertext must surface CacheError::Corrupt for authoritative
        // reads and must never fall back to a tampered column.
        {
            let conn = cache.conn.lock().expect("cache mutex");
            conn.execute(
                "UPDATE sessions SET summary=X'000102', agent_id='agent-evil'
                  WHERE host_id='host-1' AND session_id='session-corrupt'",
                [],
            )
            .unwrap();
        }
        assert!(matches!(
            cache.get_session(&session_key("session-corrupt")),
            Err(CacheError::Corrupt)
        ));
        assert!(matches!(
            cache.load_sessions("host-1"),
            Err(CacheError::Corrupt)
        ));
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-corrupt")
                .unwrap(),
            None,
            "corrupt ciphertext must not fall back to the unauthenticated index"
        );
        assert_eq!(
            raw_session_agent(&cache, "host-1", "session-corrupt"),
            "agent-evil",
            "an unreadable summary cannot repair or authenticate the index"
        );
    }

    #[test]
    fn tampered_agent_index_never_overrides_sealed_attribution() {
        const SEALED: [&str; 3] = ["agent-a", "agent-b", "agent-c"];
        const TAMPERED: [&str; 5] = ["", "agent-a", "agent-b", "agent-c", "agent-evil"];
        for (sealed_index, sealed) in SEALED.iter().enumerate() {
            for (tamper_index, tamper) in TAMPERED.iter().enumerate() {
                let cache = Cache::open_in_memory([7; 32]).unwrap();
                let session_id = format!("sealed-{sealed_index}-tamper-{tamper_index}");
                let key = SessionKey {
                    host_id: "host-1".into(),
                    session_id: session_id.clone(),
                };
                cache
                    .put_sessions(
                        "host-1",
                        &[agent_session(&session_id, 1, sealed)],
                        "remote",
                        true,
                    )
                    .unwrap();

                tamper_session_agent(&cache, "host-1", &session_id, tamper);
                assert_eq!(
                    cache.get_session(&key).unwrap().unwrap().instance_id,
                    *sealed,
                    "get_session for sealed={sealed} tamper={tamper}"
                );
                assert_eq!(
                    raw_session_agent(&cache, "host-1", &session_id),
                    *sealed,
                    "get_session must repair the index for sealed={sealed} tamper={tamper}"
                );

                tamper_session_agent(&cache, "host-1", &session_id, tamper);
                let listed = cache.load_sessions("host-1").unwrap();
                assert_eq!(
                    listed
                        .iter()
                        .find(|session| session.session_id == session_id)
                        .map(|session| session.instance_id.as_str()),
                    Some(*sealed),
                    "load_sessions for sealed={sealed} tamper={tamper}"
                );
                assert_eq!(
                    raw_session_agent(&cache, "host-1", &session_id),
                    *sealed,
                    "load_sessions must repair the index for sealed={sealed} tamper={tamper}"
                );

                tamper_session_agent(&cache, "host-1", &session_id, tamper);
                assert_eq!(
                    cache
                        .cached_session_agent("host-1", &session_id)
                        .unwrap()
                        .as_deref(),
                    Some(*sealed),
                    "cache-first lookup for sealed={sealed} tamper={tamper}"
                );
                assert_eq!(
                    raw_session_agent(&cache, "host-1", &session_id),
                    *sealed,
                    "cache-first lookup must repair the index for sealed={sealed} tamper={tamper}"
                );
            }
        }
    }

    #[test]
    fn session_agent_mapping_is_deleted_with_replacement_and_clear() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 1, "agent-a")],
                "remote",
                true,
            )
            .unwrap();
        cache
            .put_sessions(
                "host-2",
                &[
                    agent_session("session-2", 1, "agent-b"),
                    agent_session("session-3", 2, "agent-c"),
                ],
                "remote",
                true,
            )
            .unwrap();

        cache
            .replace_sessions("host-1", &[], "remote", true)
            .unwrap();
        assert_eq!(
            cache.cached_session_agent("host-1", "session-1").unwrap(),
            None
        );
        assert_eq!(
            cache
                .cached_session_agent("host-2", "session-2")
                .unwrap()
                .as_deref(),
            Some("agent-b")
        );
        assert_eq!(
            cache
                .cached_session_agent("host-2", "session-3")
                .unwrap()
                .as_deref(),
            Some("agent-c")
        );

        // A scoped Agent replacement only removes that Agent's rows; it must
        // not leave a mapping behind for the deleted session or touch others.
        cache
            .replace_sessions_for("host-2", Some("agent-b"), &[], "remote", true)
            .unwrap();
        assert_eq!(
            cache.cached_session_agent("host-2", "session-2").unwrap(),
            None
        );
        assert_eq!(
            cache
                .cached_session_agent("host-2", "session-3")
                .unwrap()
                .as_deref(),
            Some("agent-c")
        );

        cache.clear().unwrap();
        assert_eq!(
            cache.cached_session_agent("host-2", "session-2").unwrap(),
            None
        );
        assert_eq!(
            cache.cached_session_agent("host-2", "session-3").unwrap(),
            None
        );
    }

    #[test]
    fn session_agent_mapping_migrates_and_backfills_legacy_summaries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite3");
        {
            let cache = Cache::open(&path, [7; 32]).unwrap();
            cache
                .put_sessions(
                    "host-1",
                    &[
                        agent_session("session-a", 1, "agent-a"),
                        session("session-unknown", 2),
                        agent_session("session-b", 3, "agent-b"),
                    ],
                    "remote",
                    true,
                )
                .unwrap();
        }
        // Simulate a schema-4 cache written before agent_id existed: the
        // encrypted summaries already carry instance_id, but the sessions table
        // has no readable mapping column.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions_legacy (
                     host_id TEXT NOT NULL,
                     session_id TEXT NOT NULL,
                     summary BLOB NOT NULL,
                     complete INTEGER NOT NULL,
                     source TEXT NOT NULL,
                     updated_at_unix_ms INTEGER NOT NULL,
                     seen_updated_at_unix_ms INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY(host_id,session_id)
                 );
                 INSERT INTO sessions_legacy(host_id,session_id,summary,complete,source,updated_at_unix_ms,seen_updated_at_unix_ms)
                   SELECT host_id,session_id,summary,complete,source,updated_at_unix_ms,seen_updated_at_unix_ms FROM sessions;
                 DROP TABLE sessions;
                 ALTER TABLE sessions_legacy RENAME TO sessions;
                 UPDATE meta SET value='4' WHERE key='schema_version';
                 DELETE FROM meta WHERE key='session_agents_backfilled';",
            )
            .unwrap();
        }

        let cache = Cache::open(&path, [7; 32]).unwrap();
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-a")
                .unwrap()
                .as_deref(),
            Some("agent-a")
        );
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-unknown")
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-b")
                .unwrap()
                .as_deref(),
            Some("agent-b")
        );
        {
            let conn = cache.conn.lock().expect("cache mutex");
            let stored: String = conn
                .query_row(
                    "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-a'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, "agent-a");
            let stored: String = conn
                .query_row(
                    "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-unknown'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, "");
            let version: String = conn
                .query_row(
                    "SELECT value FROM meta WHERE key='schema_version'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION.to_string());
        }
        assert_eq!(backfill_marker(&cache).as_deref(), Some("1"));
        assert_eq!(cache.load_sessions("host-1").unwrap().len(), 3);
    }

    #[test]
    fn session_agent_backfill_skips_a_corrupt_legacy_summary() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite3");
        {
            let cache = Cache::open(&path, [7; 32]).unwrap();
            cache
                .put_sessions(
                    "host-1",
                    &[
                        agent_session("session-ok", 1, "agent-a"),
                        agent_session("session-corrupt", 2, "agent-b"),
                        session("session-empty", 3),
                    ],
                    "remote",
                    true,
                )
                .unwrap();
        }
        let valid_corrupt_blob: Vec<u8> = {
            let conn = Connection::open(&path).unwrap();
            let blob = conn
                .query_row(
                    "SELECT summary FROM sessions WHERE host_id='host-1' AND session_id='session-corrupt'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions_legacy (
                     host_id TEXT NOT NULL,
                     session_id TEXT NOT NULL,
                     summary BLOB NOT NULL,
                     complete INTEGER NOT NULL,
                     source TEXT NOT NULL,
                     updated_at_unix_ms INTEGER NOT NULL,
                     seen_updated_at_unix_ms INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY(host_id,session_id)
                 );
                 INSERT INTO sessions_legacy(host_id,session_id,summary,complete,source,updated_at_unix_ms,seen_updated_at_unix_ms)
                   SELECT host_id,session_id,summary,complete,source,updated_at_unix_ms,seen_updated_at_unix_ms FROM sessions;
                 DROP TABLE sessions;
                 ALTER TABLE sessions_legacy RENAME TO sessions;
                 UPDATE meta SET value='4' WHERE key='schema_version';
                 DELETE FROM meta WHERE key='session_agents_backfilled';
                 UPDATE sessions SET summary=X'000102' WHERE session_id='session-corrupt';",
            )
            .unwrap();
            blob
        };

        // One unreadable legacy row must neither brick the upgrade/backfill nor
        // hide the mappings for the rows that are still readable.
        let cache = Cache::open(&path, [7; 32]).unwrap();
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-ok")
                .unwrap()
                .as_deref(),
            Some("agent-a")
        );
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-corrupt")
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-empty")
                .unwrap(),
            None
        );
        {
            let conn = cache.conn.lock().expect("cache mutex");
            let stored: String = conn
                .query_row(
                    "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-corrupt'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, "");
        }
        // The corrupt row still fails only when that session content is read.
        assert!(cache
            .get_session(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-corrupt".into(),
            })
            .is_err());

        // The marker is committed with the mappings, so restoring a readable
        // summary after the first upgrade must not trigger a second backfill.
        assert_eq!(backfill_marker(&cache).as_deref(), Some("1"));
        drop(cache);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE sessions SET summary=?1 WHERE host_id='host-1' AND session_id='session-corrupt'",
                params![valid_corrupt_blob],
            )
            .unwrap();
        }
        let cache = Cache::open(&path, [7; 32]).unwrap();
        assert_eq!(backfill_marker(&cache).as_deref(), Some("1"));
        // The marker suppresses the reopen backfill: the raw mapping is still
        // empty even though the restored summary is now readable.
        {
            let conn = cache.conn.lock().expect("cache mutex");
            let stored: String = conn
                .query_row(
                    "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-corrupt'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                stored, "",
                "the one-time marker must suppress a retry at open"
            );
        }
        // A lazy lookup still repairs the now-readable row on demand.
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-corrupt")
                .unwrap(),
            Some("agent-b".to_owned())
        );
        {
            let conn = cache.conn.lock().expect("cache mutex");
            let stored: String = conn
                .query_row(
                    "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-corrupt'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored, "agent-b");
        }
        assert_eq!(
            cache
                .get_session(&SessionKey {
                    host_id: "host-1".into(),
                    session_id: "session-corrupt".into(),
                })
                .unwrap()
                .unwrap()
                .instance_id,
            "agent-b"
        );
    }

    #[test]
    fn session_agent_backfill_marker_is_stable_for_new_and_reopened_caches() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache.sqlite3");
        {
            let cache = Cache::open(&path, [7; 32]).unwrap();
            assert_eq!(
                backfill_marker(&cache).as_deref(),
                Some("1"),
                "a new cache records completion even with no legacy rows"
            );
            cache
                .put_sessions(
                    "host-1",
                    &[agent_session("session-1", 1, "agent-a")],
                    "remote",
                    true,
                )
                .unwrap();
        }
        let cache = Cache::open(&path, [7; 32]).unwrap();
        assert_eq!(backfill_marker(&cache).as_deref(), Some("1"));
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-1")
                .unwrap()
                .as_deref(),
            Some("agent-a")
        );
    }

    #[test]
    fn cached_session_agent_lazily_repairs_post_marker_rows_and_ignores_corruption() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        assert_eq!(
            backfill_marker(&cache).as_deref(),
            Some("1"),
            "a new cache already ran the one-time backfill"
        );
        cache
            .put_sessions(
                "host-1",
                &[
                    agent_session("session-late", 1, "agent-c"),
                    session("session-unmapped", 2),
                ],
                "remote",
                true,
            )
            .unwrap();
        let sealed: Vec<(String, Vec<u8>)> = {
            let conn = cache.conn.lock().expect("cache mutex");
            let mut statement = conn
                .prepare("SELECT session_id, summary FROM sessions WHERE host_id='host-1'")
                .unwrap();
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap();
            rows.collect::<Result<_, _>>().unwrap()
        };
        // Insert rows after the one-time marker with an empty mapping, as an
        // out-of-band legacy writer would.
        {
            let conn = cache.conn.lock().expect("cache mutex");
            conn.execute("DELETE FROM sessions WHERE host_id='host-1'", [])
                .unwrap();
            for (session_id, summary) in &sealed {
                conn.execute(
                    "INSERT INTO sessions(host_id, session_id, summary, complete, source, updated_at_unix_ms, seen_updated_at_unix_ms, agent_id)
                     VALUES('host-1', ?1, ?2, 1, 'remote', 1, 1, '')",
                    params![session_id, summary],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO sessions(host_id, session_id, summary, complete, source, updated_at_unix_ms, seen_updated_at_unix_ms, agent_id)
                 VALUES('host-1', 'session-corrupt', X'000102', 1, 'remote', 1, 1, '')",
                [],
            )
            .unwrap();
        }

        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-late")
                .unwrap()
                .as_deref(),
            Some("agent-c")
        );
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-unmapped")
                .unwrap(),
            None
        );
        let repaired: String = cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-late'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(repaired, "agent-c");
        assert_eq!(
            cache
                .cached_session_agent("host-1", "session-corrupt")
                .unwrap(),
            None,
            "a corrupt post-marker row must be safely unmapped"
        );
        assert!(cache
            .get_session(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-corrupt".into(),
            })
            .is_err());
        assert_eq!(
            cache.cached_session_agent("host-1", "missing").unwrap(),
            None
        );
    }

    #[test]
    fn concurrent_lazy_repairs_commit_one_mapping_without_tearing() {
        let cache = std::sync::Arc::new(Cache::open_in_memory([7; 32]).unwrap());
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-race", 1, "agent-c")],
                "remote",
                true,
            )
            .unwrap();
        let blob: Vec<u8> = cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT summary FROM sessions WHERE host_id='host-1' AND session_id='session-race'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        {
            let conn = cache.conn.lock().expect("cache mutex");
            conn.execute(
                "DELETE FROM sessions WHERE host_id='host-1' AND session_id='session-race'",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO sessions(host_id, session_id, summary, complete, source, updated_at_unix_ms, seen_updated_at_unix_ms, agent_id)
                 VALUES('host-1', 'session-race', ?1, 1, 'remote', 1, 1, '')",
                params![blob],
            )
            .unwrap();
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let cache = std::sync::Arc::clone(&cache);
            let barrier = std::sync::Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                cache
                    .cached_session_agent("host-1", "session-race")
                    .unwrap()
            }));
        }
        barrier.wait();
        for thread in threads {
            assert_eq!(thread.join().unwrap().as_deref(), Some("agent-c"));
        }
        let stored: String = cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id='host-1' AND session_id='session-race'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, "agent-c");
    }

    #[test]
    fn seen_marks_baseline_on_first_insert_survive_replace_and_advance_monotonically() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        let mut s1 = SessionSummary::from(whalerein_proto::SessionSummary {
            session_id: "s-1".into(),
            title: "one".into(),
            updated_at_unix_ms: 1_000,
            ..Default::default()
        });
        let s2 = SessionSummary::from(whalerein_proto::SessionSummary {
            session_id: "s-2".into(),
            title: "two".into(),
            updated_at_unix_ms: 2_000,
            ..Default::default()
        });

        // Cold-start replace baselines seen_updated_at_unix_ms to updated_at_unix_ms.
        cache
            .replace_sessions("host-1", &[s1.clone(), s2.clone()], "remote", true)
            .unwrap();
        let marks = cache.session_seen_marks("host-1").unwrap();
        assert_eq!(marks.get("s-1"), Some(&1_000));
        assert_eq!(marks.get("s-2"), Some(&2_000));

        // Later remote refresh with newer updated_at_unix_ms preserves previous seen mark.
        s1.updated_at_unix_ms = 1_500;
        cache
            .replace_sessions("host-1", &[s1.clone(), s2.clone()], "remote", true)
            .unwrap();
        let marks = cache.session_seen_marks("host-1").unwrap();
        assert_eq!(marks.get("s-1"), Some(&1_000));
        assert_eq!(marks.get("s-2"), Some(&2_000));

        // mark_session_seen advances monotonically and ignores regressions or <= 0.
        cache.mark_session_seen("host-1", "s-1", 1_500).unwrap();
        cache.mark_session_seen("host-1", "s-1", 1_200).unwrap();
        cache.mark_session_seen("host-1", "s-1", 0).unwrap();
        assert_eq!(
            cache.session_seen_marks("host-1").unwrap().get("s-1"),
            Some(&1_500)
        );
    }
}
