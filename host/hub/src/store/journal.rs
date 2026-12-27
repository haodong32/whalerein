//! Durable operation admission, terminal results and recovery.

use std::fmt;

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use super::{Store, StoreError, StoreResult};
use crate::util::now_unix_ms;

/// Detail recorded when an `admitted` row is reconciled after the Host that
/// admitted it is gone. The native effect may or may not have happened.
pub(crate) const RECOVERED_AFTER_RESTART_DETAIL: &str =
    "recovered after restart; the native effect is uncertain";

/// State of one durable operation journal row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JournalState {
    Admitted,
    Confirmed,
    Rejected,
    Unknown,
    Denied,
    FailedBeforeDispatch,
}

impl JournalState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Confirmed => "confirmed",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
            Self::Denied => "denied",
            Self::FailedBeforeDispatch => "failed_before_dispatch",
        }
    }

    pub(super) fn parse(value: &str) -> Self {
        match value {
            "confirmed" => Self::Confirmed,
            "rejected" => Self::Rejected,
            "unknown" => Self::Unknown,
            "denied" => Self::Denied,
            "failed_before_dispatch" => Self::FailedBeforeDispatch,
            _ => Self::Admitted,
        }
    }
}

/// Result of an insert-or-find journal admission.
pub enum Admission {
    /// This call created the journal row and owns dispatch.
    Inserted,
    /// Another attempt already recorded this operation.
    Existing(Box<JournalRow>),
    /// The question could no longer accept an answer at admission.
    DecisionTaken,
}

/// Result of atomically reserving an approval decision.
pub enum ApprovalAdmission {
    Inserted,
    Existing(Box<JournalRow>),
    AlreadyResolved,
    Expired,
    Unavailable,
}

/// Durable operation journal row.
#[derive(Clone)]
pub struct JournalRow {
    pub grant_id: String,
    pub operation_id: String,
    pub digest: String,
    pub kind: String,
    pub instance_public: Option<String>,
    pub public_session: Option<String>,
    pub incarnation: Option<String>,
    pub state: JournalState,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub result: Option<String>,
}

impl fmt::Debug for JournalRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JournalRow")
            .field("operation_id", &self.operation_id)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Values admitted for one operation.
pub struct NewJournal<'a> {
    pub grant_id: &'a str,
    pub operation_id: &'a str,
    pub digest: &'a str,
    pub kind: &'a str,
    pub instance_public: Option<&'a str>,
    pub public_session: Option<&'a str>,
    pub incarnation: Option<&'a str>,
}

impl Store {
    /// Reconcile durable operation admissions left by a Host process that
    /// stopped before recording their terminal outcome.
    ///
    /// The state-lock owner calls this once while opening a Hub. An `admitted`
    /// row can only belong to a previous process at that point: this Host has
    /// not dispatched anything yet, and the single-writer state lock fences
    /// concurrent Hub processes. Recording `unknown` now makes later duplicate
    /// commands report the uncertain outcome instead of "still in progress"
    /// forever, and matches the recovery `Hub::recover` would report.
    ///
    /// An approval or question reservation is taken in the same admission step
    /// as the journal row. Leaving that reservation behind would hide the
    /// native approval or question after a restart: `Hub::approvals` skips
    /// aliases that already carry a decision, and `sessions_needing_confirmation`
    /// ignores decided aliases. Release those reservations with the journal
    /// row; the adapter still re-checks its native guard when a new decision is
    /// submitted, so a native effect that did land cannot be applied twice.
    pub(crate) fn recover_interrupted_admissions(&self) -> StoreResult<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let recovered = tx.execute(
            "UPDATE journal SET state = 'unknown', detail = ?1, updated_at = ?2
             WHERE state = 'admitted'",
            params![RECOVERED_AFTER_RESTART_DETAIL, now_unix_ms()],
        )?;
        tx.execute(
            "UPDATE approvals SET decision = NULL, outcome = NULL, decided_at = NULL
             WHERE outcome = 'admitted'",
            [],
        )?;
        tx.execute(
            "UPDATE questions SET answered_at = NULL, outcome = NULL
             WHERE outcome = 'admitted'",
            [],
        )?;
        tx.commit()?;
        Ok(recovered)
    }

    pub fn admit_journal(&self, authority: &str, entry: &NewJournal<'_>) -> StoreResult<Admission> {
        let now = now_unix_ms();
        let inserted = self.lock().execute(
            "INSERT OR IGNORE INTO journal(authority, grant_id, operation_id, digest, kind,
                                           instance_public, public_session, incarnation, state,
                                           created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'admitted', ?9, ?9)",
            params![
                authority,
                entry.grant_id,
                entry.operation_id,
                entry.digest,
                entry.kind,
                entry.instance_public,
                entry.public_session,
                entry.incarnation,
                now,
            ],
        )?;
        if inserted == 1 {
            return Ok(Admission::Inserted);
        }
        let row = self
            .journal_entry(authority, entry.grant_id, entry.operation_id)?
            .ok_or_else(|| StoreError::Corrupt("journal insert was ignored".into()))?;
        Ok(Admission::Existing(Box::new(row)))
    }

    /// Record a terminal pre-dispatch outcome without ever admitting a native
    /// call. Used for policy denials and failures before dispatch.
    pub fn record_journal(
        &self,
        authority: &str,
        entry: &NewJournal<'_>,
        state: JournalState,
        code: Option<&str>,
        detail: Option<&str>,
    ) -> StoreResult<Admission> {
        let now = now_unix_ms();
        let inserted = self.lock().execute(
            "INSERT OR IGNORE INTO journal(authority, grant_id, operation_id, digest, kind,
                                           instance_public, public_session, incarnation, state,
                                           code, detail, created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
            params![
                authority,
                entry.grant_id,
                entry.operation_id,
                entry.digest,
                entry.kind,
                entry.instance_public,
                entry.public_session,
                entry.incarnation,
                state.as_str(),
                code,
                detail,
                now,
            ],
        )?;
        if inserted == 1 {
            return Ok(Admission::Inserted);
        }
        let row = self
            .journal_entry(authority, entry.grant_id, entry.operation_id)?
            .ok_or_else(|| StoreError::Corrupt("journal insert was ignored".into()))?;
        Ok(Admission::Existing(Box::new(row)))
    }

    /// Atomically admit an approval decision and reserve the only decision.
    pub fn admit_approval(
        &self,
        authority: &str,
        entry: &NewJournal<'_>,
        public_id: &str,
        decision: &str,
        now: i64,
    ) -> StoreResult<ApprovalAdmission> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO journal(authority, grant_id, operation_id, digest, kind,
                                           instance_public, public_session, incarnation, state,
                                           created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'admitted', ?9, ?9)",
            params![
                authority,
                entry.grant_id,
                entry.operation_id,
                entry.digest,
                entry.kind,
                entry.instance_public,
                entry.public_session,
                entry.incarnation,
                now,
            ],
        )?;
        if inserted == 0 {
            let row = journal_entry_tx(&tx, authority, entry.grant_id, entry.operation_id)?
                .ok_or_else(|| StoreError::Corrupt("approval journal insert was ignored".into()))?;
            tx.commit()?;
            return Ok(ApprovalAdmission::Existing(Box::new(row)));
        }
        let changed = tx.execute(
            "UPDATE approvals SET decision = ?3, outcome = 'admitted', decided_at = ?4
             WHERE authority = ?1 AND public_id = ?2 AND retired = 0 AND active = 1
               AND decision IS NULL AND outcome IS NULL AND expires_at > ?4",
            params![authority, public_id, decision, now],
        )?;
        if changed == 0 {
            // Classify the refusal in the same snapshot as the failed update.
            let reason = tx
                .query_row(
                    "SELECT CASE
                         WHEN retired != 0 OR active != 1 THEN 'unavailable'
                         WHEN decision IS NOT NULL OR outcome IS NOT NULL THEN 'resolved'
                         WHEN expires_at <= ?3 THEN 'expired'
                         ELSE 'unavailable'
                     END FROM approvals WHERE authority = ?1 AND public_id = ?2",
                    params![authority, public_id, now],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            tx.rollback()?;
            return Ok(match reason.as_deref() {
                Some("resolved") => ApprovalAdmission::AlreadyResolved,
                Some("expired") => ApprovalAdmission::Expired,
                _ => ApprovalAdmission::Unavailable,
            });
        }
        tx.commit()?;
        Ok(ApprovalAdmission::Inserted)
    }

    /// Atomically admit a question answer and reserve the only answer.
    pub fn admit_answer(
        &self,
        authority: &str,
        entry: &NewJournal<'_>,
        public_id: &str,
        now: i64,
    ) -> StoreResult<Admission> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO journal(authority, grant_id, operation_id, digest, kind,
                                           instance_public, public_session, incarnation, state,
                                           created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'admitted', ?9, ?9)",
            params![
                authority,
                entry.grant_id,
                entry.operation_id,
                entry.digest,
                entry.kind,
                entry.instance_public,
                entry.public_session,
                entry.incarnation,
                now,
            ],
        )?;
        if inserted == 0 {
            let row = journal_entry_tx(&tx, authority, entry.grant_id, entry.operation_id)?;
            tx.commit()?;
            return Ok(match row {
                Some(row) => Admission::Existing(Box::new(row)),
                None => Admission::DecisionTaken,
            });
        }
        let changed = tx.execute(
            "UPDATE questions SET answered_at = ?3, outcome = 'admitted'
             WHERE authority = ?1 AND public_id = ?2 AND retired = 0 AND active = 1
               AND answered_at IS NULL AND outcome IS NULL AND expires_at > ?3",
            params![authority, public_id, now],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(Admission::DecisionTaken);
        }
        tx.commit()?;
        Ok(Admission::Inserted)
    }

    pub fn journal_entry(
        &self,
        authority: &str,
        grant_id: &str,
        operation_id: &str,
    ) -> StoreResult<Option<JournalRow>> {
        let conn = self.lock();
        journal_entry_conn(&conn, authority, grant_id, operation_id)
    }

    /// Resolve one journal row by its submitted operation id inside a public
    /// session. Message replies use this index; the grant is not known to the
    /// caller, so the public session is the scope check.
    pub fn journal_for_session(
        &self,
        authority: &str,
        operation_id: &str,
        public_session: &str,
    ) -> StoreResult<Option<JournalRow>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                &format!(
                    "{JOURNAL_SELECT} FROM journal j WHERE j.authority = ?1 \
                     AND j.operation_id = ?2 AND j.public_session = ?3"
                ),
                params![authority, operation_id, public_session],
                journal_from_row,
            )
            .optional()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_journal(
        &self,
        authority: &str,
        grant_id: &str,
        operation_id: &str,
        state: JournalState,
        code: Option<&str>,
        detail: Option<&str>,
        result: Option<&str>,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE journal SET state = ?4, code = ?5, detail = ?6, result = ?7, updated_at = ?8
             WHERE authority = ?1 AND grant_id = ?2 AND operation_id = ?3",
            params![
                authority,
                grant_id,
                operation_id,
                state.as_str(),
                code,
                detail,
                result,
                now_unix_ms(),
            ],
        )?;
        Ok(())
    }

    /// Recover the original operation for a device, never crossing scopes.
    ///
    /// A row left `admitted` by a crash is durably reported as `unknown`; it is
    /// never handed back to a dispatcher for another native invocation.
    pub fn recover_journal(
        &self,
        authority: &str,
        device: &str,
        operation_id: &str,
    ) -> StoreResult<Option<JournalRow>> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let row: Option<JournalRow> = tx
            .query_row(
                &format!(
                    "{JOURNAL_SELECT} FROM journal j
                     JOIN grants g ON g.authority = j.authority AND g.grant_id = j.grant_id
                     WHERE j.authority = ?1 AND g.device_id = ?2 AND j.operation_id = ?3
                     ORDER BY j.updated_at DESC LIMIT 1"
                ),
                params![authority, device, operation_id],
                journal_from_row,
            )
            .optional()?;
        let row = match row {
            Some(mut row) if row.state == JournalState::Admitted => {
                tx.execute(
                    "UPDATE journal SET state = 'unknown', detail = ?4, updated_at = ?5
                     WHERE authority = ?1 AND grant_id = ?2 AND operation_id = ?3
                       AND state = 'admitted'",
                    params![
                        authority,
                        row.grant_id,
                        row.operation_id,
                        RECOVERED_AFTER_RESTART_DETAIL,
                        now_unix_ms(),
                    ],
                )?;
                row.state = JournalState::Unknown;
                row.detail = Some(RECOVERED_AFTER_RESTART_DETAIL.to_string());
                Some(row)
            }
            other => other,
        };
        tx.commit()?;
        Ok(row)
    }
}

const JOURNAL_SELECT: &str = "SELECT j.grant_id, j.operation_id, j.digest, j.kind, \
    j.instance_public, j.public_session, j.incarnation, j.state, j.code, j.detail, j.result";

fn journal_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JournalRow> {
    Ok(JournalRow {
        grant_id: row.get(0)?,
        operation_id: row.get(1)?,
        digest: row.get(2)?,
        kind: row.get(3)?,
        instance_public: row.get(4)?,
        public_session: row.get(5)?,
        incarnation: row.get(6)?,
        state: JournalState::parse(&row.get::<_, String>(7)?),
        code: row.get(8)?,
        detail: row.get(9)?,
        result: row.get(10)?,
    })
}

fn journal_entry_conn(
    conn: &Connection,
    authority: &str,
    grant_id: &str,
    operation_id: &str,
) -> StoreResult<Option<JournalRow>> {
    Ok(conn
        .query_row(
            &format!(
                "{JOURNAL_SELECT} FROM journal j WHERE j.authority = ?1 AND j.grant_id = ?2 \
                 AND j.operation_id = ?3"
            ),
            params![authority, grant_id, operation_id],
            journal_from_row,
        )
        .optional()?)
}

fn journal_entry_tx(
    tx: &Transaction<'_>,
    authority: &str,
    grant_id: &str,
    operation_id: &str,
) -> StoreResult<Option<JournalRow>> {
    journal_entry_conn(tx, authority, grant_id, operation_id)
}
