//! Session inventory and public approval and question aliases.

use std::collections::BTreeSet;
use std::fmt;

use rusqlite::{params, OptionalExtension, Transaction};

use super::{Store, StoreError, StoreResult};
use crate::types::{
    ApprovalRequest, PublicApprovalId, PublicQuestionId, PublicSessionId, QuestionOption,
    QuestionRequest, SessionSummary,
};
use crate::util::now_unix_ms;

/// One session alias plus its current inventory metadata.
#[derive(Clone)]
pub struct SessionRow {
    pub public_id: String,
    pub registration: String,
    pub agent_id: String,
    pub incarnation: String,
    pub native_id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub parent_session_id: Option<String>,
    pub active: bool,
    pub stale: bool,
    pub scope_store_id: Option<String>,
    pub scope_proved: bool,
    pub verified_target: bool,
    pub generation: u64,
    pub updated_at_unix_ms: i64,
    pub running: bool,
    pub queued_prompts: u32,
    pub archived: bool,
    pub needs_confirmation: bool,
}

impl fmt::Debug for SessionRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionRow")
            .field("public_id", &self.public_id)
            .field("active", &self.active)
            .field("stale", &self.stale)
            .finish_non_exhaustive()
    }
}

/// Public approval alias bound to one instance, incarnation and native request.
#[derive(Clone)]
pub struct ApprovalRow {
    pub public_id: String,
    pub registration: String,
    pub incarnation: String,
    pub public_session: String,
    pub native_session: String,
    pub native_turn: Option<String>,
    pub native_id: String,
    pub native_guard: String,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub retired: bool,
    pub active: bool,
    pub decision: Option<String>,
    pub outcome: Option<String>,
}

impl fmt::Debug for ApprovalRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovalRow")
            .field("public_id", &self.public_id)
            .field("version", &self.version)
            .field("retired", &self.retired)
            .field("decision", &self.decision)
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

/// Public question alias.
#[derive(Clone)]
pub struct QuestionRow {
    pub public_id: String,
    pub registration: String,
    pub incarnation: String,
    pub public_session: String,
    pub native_session: String,
    pub native_turn: Option<String>,
    pub native_id: String,
    pub native_guard: String,
    pub prompt: String,
    pub options: Vec<QuestionOption>,
    pub allows_free_text: bool,
    pub answers: Option<usize>,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub retired: bool,
    pub active: bool,
    pub answered: bool,
    pub outcome: Option<String>,
}

impl fmt::Debug for QuestionRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuestionRow")
            .field("public_id", &self.public_id)
            .field("version", &self.version)
            .field("retired", &self.retired)
            .field("answered", &self.answered)
            .finish_non_exhaustive()
    }
}

impl Store {
    pub fn session_by_public(
        &self,
        authority: &str,
        public_id: &str,
    ) -> StoreResult<Option<SessionRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!("{SESSION_SELECT} WHERE authority = ?1 AND public_id = ?2"),
                params![authority, public_id],
                session_from_row,
            )
            .optional()?)
    }

    pub fn session_by_native(
        &self,
        authority: &str,
        registration: &str,
        native_id: &str,
    ) -> StoreResult<Option<SessionRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "{SESSION_SELECT} WHERE authority = ?1 AND registration = ?2 AND native_id = ?3"
                ),
                params![authority, registration, native_id],
                session_from_row,
            )
            .optional()?)
    }

    pub fn sessions_for_instance(
        &self,
        authority: &str,
        registration: &str,
    ) -> StoreResult<Vec<SessionRow>> {
        let conn = self.lock();
        let mut statement = conn.prepare(&format!(
            "{SESSION_SELECT} WHERE authority = ?1 AND registration = ?2 ORDER BY updated_at DESC"
        ))?;
        let rows = statement.query_map(params![authority, registration], session_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Whether this instance already holds inventory for `generation`.
    ///
    /// A completed empty listing has no rows, so a cold inventory is the only
    /// state that forces a synchronous first-page fetch; the cost of that
    /// fetch for a legitimately empty source stays one bounded page.
    pub fn inventory_present(
        &self,
        authority: &str,
        registration: &str,
        generation: u64,
    ) -> StoreResult<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (SELECT 1 FROM sessions
             WHERE authority = ?1 AND registration = ?2 AND generation = ?3 AND active = 1)",
            params![authority, registration, generation as i64],
            |row| row.get(0),
        )?)
    }

    /// Create or refresh one alias inside an open transaction.
    fn upsert_session_tx(
        tx: &Transaction<'_>,
        authority: &str,
        registration: &str,
        incarnation: &str,
        summary: &SessionSummary,
        generation: u64,
    ) -> StoreResult<String> {
        let existing: Option<String> = tx
            .query_row(
                "SELECT public_id FROM sessions
                 WHERE authority = ?1 AND registration = ?2 AND native_id = ?3",
                params![authority, registration, summary.native_id.0],
                |row| row.get(0),
            )
            .optional()?;
        let (store_id, proved) = scope_columns(&summary.scope);
        let public_id = match existing {
            Some(public_id) => {
                tx.execute(
                    "UPDATE sessions SET incarnation = ?4, title = ?5, cwd = ?6, active = 1,
                            stale = 0, scope_store_id = ?7, scope_proved = ?8,
                            verified_target = ?9, generation = ?10,
                            updated_at = MAX(updated_at, ?11),
                            running = ?12, queued_prompts = ?13, archived = ?14,
                            needs_confirmation = ?15
                     WHERE authority = ?1 AND registration = ?2 AND native_id = ?3",
                    params![
                        authority,
                        registration,
                        summary.native_id.0,
                        incarnation,
                        summary.title,
                        summary.cwd,
                        store_id,
                        proved as i64,
                        summary.verified_target as i64,
                        generation as i64,
                        summary.updated_at_unix_ms,
                        summary.running as i64,
                        summary.queued_prompts as i64,
                        summary.archived as i64,
                        summary.needs_confirmation as i64,
                    ],
                )?;
                public_id
            }
            None => {
                let public_id = PublicSessionId::generate().as_str().to_string();
                tx.execute(
                    "INSERT INTO sessions(authority, public_id, registration, incarnation,
                                          native_id, title, cwd, active, stale, scope_store_id,
                                          scope_proved, verified_target, generation,
                                          updated_at, created_at, agent_id, running,
                                          queued_prompts, archived, needs_confirmation)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 0, ?8, ?9, ?10, ?11, ?12, ?13,
                         (SELECT agent_id FROM agents WHERE authority_id = ?1 AND registration = ?3),
                         ?14, ?15, ?16, ?17)",
                    params![
                        authority,
                        public_id,
                        registration,
                        incarnation,
                        summary.native_id.0,
                        summary.title,
                        summary.cwd,
                        store_id,
                        proved as i64,
                        summary.verified_target as i64,
                        generation as i64,
                        summary.updated_at_unix_ms,
                        now_unix_ms(),
                        summary.running as i64,
                        summary.queued_prompts as i64,
                        summary.archived as i64,
                        summary.needs_confirmation as i64,
                    ],
                )?;
                public_id
            }
        };
        Ok(public_id)
    }

    /// Replace membership with the completed final page for `generation`.
    ///
    /// Returns `false` when the instance is no longer checked or the page was
    /// captured for an older visibility generation; such a page never changes
    /// membership.
    pub fn replace_instance_inventory(
        &self,
        authority: &str,
        registration: &str,
        generation: u64,
        incarnation: &str,
        sessions: &[SessionSummary],
    ) -> StoreResult<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let eligible: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM agents
             WHERE authority_id = ?1 AND registration = ?2 AND checked = 1
                 AND visibility_generation = ?3 AND current_instance_id = ?4
                 AND state IN ('ready', 'stale'))",
            params![authority, registration, generation, incarnation],
            |row| row.get(0),
        )?;
        if !eligible {
            tx.rollback()?;
            return Ok(false);
        }
        let mut retained = BTreeSet::new();
        for summary in sessions {
            retained.insert(summary.native_id.0.clone());
            Self::upsert_session_tx(
                &tx,
                authority,
                registration,
                incarnation,
                summary,
                generation,
            )?;
        }
        let existing: Vec<String> = {
            let mut statement = tx.prepare(
                "SELECT native_id FROM sessions
                 WHERE authority = ?1 AND registration = ?2 AND active = 1",
            )?;
            let rows = statement.query_map(params![authority, registration], |row| row.get(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        for native_id in existing {
            if !retained.contains(&native_id) {
                tx.execute(
                    "UPDATE sessions SET active = 0, stale = 1
                     WHERE authority = ?1 AND registration = ?2 AND native_id = ?3",
                    params![authority, registration, native_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    /// Apply a partial page: keep membership, insert/refresh observed facts,
    /// and leave prior rows that this page did not observe marked stale.
    ///
    /// Membership is intentionally not replaced: rows absent from a partial
    /// page stay active and stale until a completed page confirms their
    /// removal. Rows observed on this live page are fresh even though the
    /// inventory collection itself is not complete.
    pub fn apply_partial_inventory(
        &self,
        authority: &str,
        registration: &str,
        generation: u64,
        incarnation: &str,
        sessions: &[SessionSummary],
    ) -> StoreResult<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let eligible: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM agents
             WHERE authority_id = ?1 AND registration = ?2 AND checked = 1
                 AND visibility_generation = ?3 AND current_instance_id = ?4
                 AND state IN ('ready', 'stale'))",
            params![authority, registration, generation, incarnation],
            |row| row.get(0),
        )?;
        if !eligible {
            tx.rollback()?;
            return Ok(false);
        }
        tx.execute(
            "UPDATE sessions SET stale = 1 WHERE authority = ?1 AND registration = ?2 AND active = 1",
            params![authority, registration],
        )?;
        for summary in sessions {
            Self::upsert_session_tx(
                &tx,
                authority,
                registration,
                incarnation,
                summary,
                generation,
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Insert or refresh the rows of one first page.
    ///
    /// A cold inventory has no membership to preserve, so a partial first page
    /// must still expose its rows while the remaining pages are backfilled. It
    /// never deactivates rows missing from the page: only a completed listing
    /// proves deletion. Rows observed on this live page stay fresh; rows kept
    /// from an older inventory remain stale until a completed page confirms
    /// them.
    ///
    /// A warm inventory (active rows already present at this generation) is
    /// polled by the active-client catalog reconciler with first-page-only
    /// reads. Such a read cannot confirm rows on later pages, so it must not
    /// mark the unobserved tail stale; only the observed rows are refreshed.
    pub fn apply_first_inventory_page(
        &self,
        authority: &str,
        registration: &str,
        generation: u64,
        incarnation: &str,
        sessions: &[SessionSummary],
    ) -> StoreResult<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let eligible: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM agents
             WHERE authority_id = ?1 AND registration = ?2 AND checked = 1
                 AND visibility_generation = ?3 AND current_instance_id = ?4
                 AND state IN ('ready', 'stale'))",
            params![authority, registration, generation, incarnation],
            |row| row.get(0),
        )?;
        if !eligible {
            tx.rollback()?;
            return Ok(false);
        }
        let warm: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sessions
             WHERE authority = ?1 AND registration = ?2 AND generation = ?3 AND active = 1)",
            params![authority, registration, generation as i64],
            |row| row.get(0),
        )?;
        if !warm {
            tx.execute(
                "UPDATE sessions SET stale = 1 WHERE authority = ?1 AND registration = ?2 AND active = 1",
                params![authority, registration],
            )?;
        }
        for summary in sessions {
            Self::upsert_session_tx(
                &tx,
                authority,
                registration,
                incarnation,
                summary,
                generation,
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Register one session created on the exact runtime. This never replaces
    /// membership; it only adds or refreshes the created row.
    pub fn upsert_created_session(
        &self,
        authority: &str,
        registration: &str,
        generation: u64,
        incarnation: &str,
        summary: &crate::types::SessionSummary,
        parent_session_id: Option<&str>,
    ) -> StoreResult<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let (checked, current, current_incarnation): (i64, u64, String) = tx.query_row(
            "SELECT checked, visibility_generation, COALESCE(current_instance_id, '') FROM agents
             WHERE authority_id = ?1 AND registration = ?2",
            params![authority, registration],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if checked == 0 || current != generation || current_incarnation != incarnation {
            tx.rollback()?;
            return Ok(false);
        }
        Self::upsert_session_tx(
            &tx,
            authority,
            registration,
            incarnation,
            summary,
            generation,
        )?;
        if let Some(parent) = parent_session_id {
            tx.execute(
                "UPDATE sessions SET parent_session_id = ?4
                 WHERE authority = ?1 AND registration = ?2 AND native_id = ?3
                   AND parent_session_id IS NULL AND public_id <> ?4",
                params![authority, registration, summary.native_id.0, parent],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn deactivate_sessions(&self, authority: &str, registration: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE sessions SET active = 0, stale = 1
             WHERE authority = ?1 AND registration = ?2",
            params![authority, registration],
        )?;
        Ok(())
    }

    pub fn mark_sessions_stale(&self, authority: &str, registration: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE sessions SET stale = 1
             WHERE authority = ?1 AND registration = ?2 AND active = 1",
            params![authority, registration],
        )?;
        Ok(())
    }

    /// Update one active session's cached `running` state and optionally
    /// advance its `updated_at` watermark (monotonically). Returns `true` when
    /// the stored row changed.
    pub fn record_session_activity(
        &self,
        authority: &str,
        public_id: &str,
        running: bool,
        updated_at_unix_ms: Option<i64>,
    ) -> StoreResult<bool> {
        let changed = match updated_at_unix_ms.filter(|&ts| ts > 0) {
            Some(ts) => self.lock().execute(
                "UPDATE sessions
                 SET running = ?3,
                     updated_at = MAX(updated_at, ?4)
                 WHERE authority = ?1 AND public_id = ?2 AND active = 1
                   AND (running <> ?3 OR updated_at < ?4)",
                params![authority, public_id, running as i64, ts],
            )?,
            None => self.lock().execute(
                "UPDATE sessions SET running = ?3
                 WHERE authority = ?1 AND public_id = ?2 AND active = 1 AND running <> ?3",
                params![authority, public_id, running as i64],
            )?,
        };
        Ok(changed > 0)
    }

    /// Update one active session's cached `needs_confirmation` flag. Returns
    /// `true` when the stored value changed.
    pub fn set_session_needs_confirmation(
        &self,
        authority: &str,
        public_id: &str,
        needs_confirmation: bool,
    ) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "UPDATE sessions SET needs_confirmation = ?3
             WHERE authority = ?1 AND public_id = ?2 AND active = 1 AND needs_confirmation <> ?3",
            params![authority, public_id, needs_confirmation as i64],
        )?;
        Ok(changed > 0)
    }

    /// Update one active session's cached `running` state. Returns `true` when
    /// the stored value changed. When a turn ends (`running == false`), the
    /// cached `updated_at` advances monotonically so clients waiting on the
    /// session list can detect unread completion immediately.
    pub fn set_session_running(
        &self,
        authority: &str,
        public_id: &str,
        running: bool,
    ) -> StoreResult<bool> {
        let bump = (!running).then(crate::util::now_unix_ms);
        self.record_session_activity(authority, public_id, running, bump)
    }

    // ------------------------------------------------------------------
    // Approvals and questions
    // ------------------------------------------------------------------

    pub fn alias_approval(
        &self,
        authority: &str,
        registration: &str,
        incarnation: &str,
        public_session: &str,
        request: &ApprovalRequest,
    ) -> StoreResult<ApprovalRow> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let existing: Option<ApprovalRow> = tx
            .query_row(
                &format!(
                    "{APPROVAL_SELECT} WHERE authority = ?1 AND registration = ?2 \
                     AND incarnation = ?3 AND native_id = ?4 AND active = 1"
                ),
                params![authority, registration, incarnation, request.native_id],
                approval_from_row,
            )
            .optional()?;
        if let Some(row) = existing {
            // The native turn is part of request identity: sources may recycle
            // a native id in a later turn with otherwise identical fields.
            let same_request = row.native_session == request.session.0
                && row.public_session == public_session
                && row.native_turn.as_deref() == request.turn.as_ref().map(|turn| turn.0.as_str())
                && row.tool_name == request.tool_name
                && row.call_id == request.call_id
                && row.reason == request.reason
                && row.version == request.version
                && row.expires_at_unix_ms == request.expires_at_unix_ms
                && row.native_guard == request.native_guard;
            if same_request {
                tx.commit()?;
                return Ok(row);
            }
            // The source recycled a native id for a different live request.
            // Supersede the old mapping; its public id can no longer resolve.
            tx.execute(
                "UPDATE approvals SET active = 0, retired = 1
                 WHERE authority = ?1 AND public_id = ?2",
                params![authority, row.public_id],
            )?;
        }
        let public_id = PublicApprovalId::generate().as_str().to_string();
        tx.execute(
            "INSERT INTO approvals(authority, public_id, registration, incarnation,
                                   public_session, native_session, native_turn, native_id,
                                   native_guard, tool_name, call_id, reason, version, expires_at,
                                   retired, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 0, ?15)",
            params![
                authority,
                public_id,
                registration,
                incarnation,
                public_session,
                request.session.0,
                request.turn.as_ref().map(|turn| turn.0.as_str()),
                request.native_id,
                request.native_guard,
                request.tool_name,
                request.call_id,
                request.reason,
                request.version,
                request.expires_at_unix_ms,
                now_unix_ms(),
            ],
        )?;
        let row = tx.query_row(
            &format!("{APPROVAL_SELECT} WHERE authority = ?1 AND public_id = ?2"),
            params![authority, public_id],
            approval_from_row,
        )?;
        tx.commit()?;
        Ok(row)
    }

    pub fn approval_by_public(
        &self,
        authority: &str,
        public_id: &str,
    ) -> StoreResult<Option<ApprovalRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!("{APPROVAL_SELECT} WHERE authority = ?1 AND public_id = ?2"),
                params![authority, public_id],
                approval_from_row,
            )
            .optional()?)
    }

    pub fn approval_by_native(
        &self,
        authority: &str,
        registration: &str,
        incarnation: &str,
        native_id: &str,
    ) -> StoreResult<Option<ApprovalRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "{APPROVAL_SELECT} WHERE authority = ?1 AND registration = ?2 \
                     AND incarnation = ?3 AND native_id = ?4 AND active = 1"
                ),
                params![authority, registration, incarnation, native_id],
                approval_from_row,
            )
            .optional()?)
    }

    pub fn retire_approvals(&self, authority: &str, registration: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE approvals SET retired = 1, active = 0
             WHERE authority = ?1 AND registration = ?2",
            params![authority, registration],
        )?;
        Ok(())
    }

    pub fn complete_approval(
        &self,
        authority: &str,
        public_id: &str,
        outcome: &str,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE approvals SET outcome = ?3 WHERE authority = ?1 AND public_id = ?2",
            params![authority, public_id, outcome],
        )?;
        Ok(())
    }

    /// Release a reservation when the dispatch never reached the adapter.
    pub fn release_approval(&self, authority: &str, public_id: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE approvals SET decision = NULL, outcome = NULL, decided_at = NULL
             WHERE authority = ?1 AND public_id = ?2 AND outcome = 'admitted'",
            params![authority, public_id],
        )?;
        Ok(())
    }

    pub fn alias_question(
        &self,
        authority: &str,
        registration: &str,
        incarnation: &str,
        public_session: &str,
        request: &QuestionRequest,
    ) -> StoreResult<QuestionRow> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let existing: Option<QuestionRow> = tx
            .query_row(
                &format!(
                    "{QUESTION_SELECT} WHERE authority = ?1 AND registration = ?2 \
                     AND incarnation = ?3 AND native_id = ?4 AND active = 1"
                ),
                params![authority, registration, incarnation, request.native_id],
                question_from_row,
            )
            .optional()?;
        if let Some(row) = existing {
            // The native turn is part of request identity: sources may recycle
            // a native id in a later turn with otherwise identical fields.
            let same_request = row.native_session == request.session.0
                && row.public_session == public_session
                && row.native_turn.as_deref() == request.turn.as_ref().map(|turn| turn.0.as_str())
                && row.prompt == request.prompt
                && row.version == request.version
                && row.expires_at_unix_ms == request.expires_at_unix_ms
                && row.native_guard == request.native_guard
                && row.options == request.options
                && row.allows_free_text == request.allows_free_text
                && row.answers == request.answers;
            if same_request {
                tx.commit()?;
                return Ok(row);
            }
            tx.execute(
                "UPDATE questions SET active = 0, retired = 1
                 WHERE authority = ?1 AND public_id = ?2",
                params![authority, row.public_id],
            )?;
        }
        let public_id = PublicQuestionId::generate().as_str().to_string();
        let options = serde_json::to_string(&request.options)
            .map_err(|error| StoreError::Corrupt(error.to_string()))?;
        tx.execute(
            "INSERT INTO questions(authority, public_id, registration, incarnation,
                                   public_session, native_session, native_turn, native_id,
                                   native_guard, prompt, options, allows_free_text, answers,
                                   version, expires_at, retired, created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 0, ?16)",
            params![
                authority,
                public_id,
                registration,
                incarnation,
                public_session,
                request.session.0,
                request.turn.as_ref().map(|turn| turn.0.as_str()),
                request.native_id,
                request.native_guard,
                request.prompt,
                options,
                request.allows_free_text as i64,
                request.answers.map(|value| value as i64),
                request.version,
                request.expires_at_unix_ms,
                now_unix_ms(),
            ],
        )?;
        let row = tx.query_row(
            &format!("{QUESTION_SELECT} WHERE authority = ?1 AND public_id = ?2"),
            params![authority, public_id],
            question_from_row,
        )?;
        tx.commit()?;
        Ok(row)
    }

    pub fn questions_for_session(
        &self,
        authority: &str,
        session: Option<&str>,
    ) -> StoreResult<Vec<QuestionRow>> {
        let conn = self.lock();
        let mut rows = Vec::new();
        match session {
            Some(session) => {
                let mut statement = conn.prepare(&format!(
                    "{QUESTION_SELECT} WHERE authority = ?1 AND public_session = ?2 AND active = 1"
                ))?;
                let iterator =
                    statement.query_map(params![authority, session], question_from_row)?;
                for row in iterator {
                    rows.push(row?);
                }
            }
            None => {
                let mut statement = conn.prepare(&format!(
                    "{QUESTION_SELECT} WHERE authority = ?1 AND active = 1"
                ))?;
                let iterator = statement.query_map(params![authority], question_from_row)?;
                for row in iterator {
                    rows.push(row?);
                }
            }
        }
        Ok(rows)
    }

    pub fn question_by_public(
        &self,
        authority: &str,
        public_id: &str,
    ) -> StoreResult<Option<QuestionRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!("{QUESTION_SELECT} WHERE authority = ?1 AND public_id = ?2"),
                params![authority, public_id],
                question_from_row,
            )
            .optional()?)
    }

    pub fn question_by_native(
        &self,
        authority: &str,
        registration: &str,
        incarnation: &str,
        native_id: &str,
    ) -> StoreResult<Option<QuestionRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "{QUESTION_SELECT} WHERE authority = ?1 AND registration = ?2 \
                     AND incarnation = ?3 AND native_id = ?4 AND active = 1"
                ),
                params![authority, registration, incarnation, native_id],
                question_from_row,
            )
            .optional()?)
    }

    pub fn retire_questions(&self, authority: &str, registration: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE questions SET retired = 1, active = 0
             WHERE authority = ?1 AND registration = ?2",
            params![authority, registration],
        )?;
        Ok(())
    }

    pub fn complete_question(
        &self,
        authority: &str,
        public_id: &str,
        outcome: &str,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE questions SET outcome = ?3 WHERE authority = ?1 AND public_id = ?2",
            params![authority, public_id, outcome],
        )?;
        Ok(())
    }

    pub fn release_question(&self, authority: &str, public_id: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE questions SET answered_at = NULL, outcome = NULL
             WHERE authority = ?1 AND public_id = ?2 AND outcome = 'admitted'",
            params![authority, public_id],
        )?;
        Ok(())
    }
    /// Public session ids that currently have at least one active, unresolved,
    /// unexpired approval or question requiring user confirmation.
    pub fn sessions_needing_confirmation(&self, authority: &str) -> StoreResult<BTreeSet<String>> {
        let now = now_unix_ms();
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT public_session FROM approvals
             WHERE authority = ?1 AND active = 1 AND retired = 0 AND outcome IS NULL AND expires_at > ?2
             UNION
             SELECT public_session FROM questions
             WHERE authority = ?1 AND active = 1 AND retired = 0 AND outcome IS NULL AND expires_at > ?2",
        )?;
        let rows = stmt.query_map(params![authority, now], |row| row.get::<_, String>(0))?;
        let mut out = BTreeSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }
}

const SESSION_SELECT: &str = "SELECT public_id, registration, incarnation, native_id, title, cwd, \
    active, stale, scope_store_id, scope_proved, verified_target, generation, updated_at, agent_id, \
    parent_session_id, running, queued_prompts, archived, needs_confirmation FROM sessions";

const APPROVAL_SELECT: &str = "SELECT public_id, registration, incarnation, public_session, \
    native_session, native_turn, native_id, native_guard, tool_name, call_id, reason, version, \
    expires_at, retired, active, decision, outcome FROM approvals";

const QUESTION_SELECT: &str = "SELECT public_id, registration, incarnation, public_session, \
    native_session, native_turn, native_id, native_guard, prompt, options, allows_free_text, \
    answers, version, expires_at, retired, active, answered_at, outcome FROM questions";

fn session_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        public_id: row.get(0)?,
        registration: row.get(1)?,
        incarnation: row.get(2)?,
        native_id: row.get(3)?,
        title: row.get(4)?,
        cwd: row.get(5)?,
        active: row.get::<_, i64>(6)? != 0,
        stale: row.get::<_, i64>(7)? != 0,
        scope_store_id: row.get(8)?,
        scope_proved: row.get::<_, i64>(9)? != 0,
        verified_target: row.get::<_, i64>(10)? != 0,
        generation: row.get(11)?,
        updated_at_unix_ms: row.get(12)?,
        agent_id: row.get(13)?,
        parent_session_id: row.get(14)?,
        running: row.get::<_, i64>(15)? != 0,
        queued_prompts: row.get::<_, i64>(16)?.max(0) as u32,
        archived: row.get::<_, i64>(17)? != 0,
        needs_confirmation: row.get::<_, i64>(18)? != 0,
    })
}

fn approval_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalRow> {
    Ok(ApprovalRow {
        public_id: row.get(0)?,
        registration: row.get(1)?,
        incarnation: row.get(2)?,
        public_session: row.get(3)?,
        native_session: row.get(4)?,
        native_turn: row.get(5)?,
        native_id: row.get(6)?,
        native_guard: row.get(7)?,
        tool_name: row.get(8)?,
        call_id: row.get(9)?,
        reason: row.get(10)?,
        version: row.get(11)?,
        expires_at_unix_ms: row.get(12)?,
        retired: row.get::<_, i64>(13)? != 0,
        active: row.get::<_, i64>(14)? != 0,
        decision: row.get(15)?,
        outcome: row.get(16)?,
    })
}

fn question_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<QuestionRow> {
    let options: String = row.get(9)?;
    Ok(QuestionRow {
        public_id: row.get(0)?,
        registration: row.get(1)?,
        incarnation: row.get(2)?,
        public_session: row.get(3)?,
        native_session: row.get(4)?,
        native_turn: row.get(5)?,
        native_id: row.get(6)?,
        native_guard: row.get(7)?,
        prompt: row.get(8)?,
        options: serde_json::from_str(&options).unwrap_or_default(),
        allows_free_text: row.get::<_, i64>(10)? != 0,
        answers: row.get::<_, Option<i64>>(11)?.map(|value| value as usize),
        version: row.get(12)?,
        expires_at_unix_ms: row.get(13)?,
        retired: row.get::<_, i64>(14)? != 0,
        active: row.get::<_, i64>(15)? != 0,
        answered: row.get::<_, Option<i64>>(16)?.is_some(),
        outcome: row.get(17)?,
    })
}

fn scope_columns(scope: &crate::types::ScopeProof) -> (Option<&str>, bool) {
    (scope.store_id.as_deref(), scope.proved_membership)
}
