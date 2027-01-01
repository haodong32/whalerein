//! Host database schema, migration ledger and private pre-migration backup.

use std::path::Path;

use rusqlite::{params, Connection, Transaction, TransactionBehavior};

use super::agents::{allocate_agent_name, display_segment};
use super::{presence, Store, StoreError, StoreResult};
use crate::state_acl::secure_state_file;

/// Latest schema understood by this build.
pub const SCHEMA_VERSION: i64 = 15;

pub(super) const SCHEMA_V1: &str = r#"
CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE grants (
    authority TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    mode TEXT NOT NULL,
    public_key TEXT NOT NULL,
    rights INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    revoked_at INTEGER,
    revoked_reason TEXT,
    PRIMARY KEY (authority, grant_id)
);
CREATE UNIQUE INDEX grants_one_active_per_device
    ON grants(authority, device_id) WHERE revoked_at IS NULL;
CREATE INDEX grants_device ON grants(authority, device_id);


CREATE TABLE instances (
    authority TEXT NOT NULL,
    public_id TEXT NOT NULL,
    registration TEXT NOT NULL,
    product_key TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    label TEXT NOT NULL,
    endpoint_fingerprint TEXT NOT NULL,
    store_kind TEXT NOT NULL,
    store_id TEXT,
    store_opt_in INTEGER NOT NULL,
    capabilities TEXT NOT NULL,
    availability TEXT NOT NULL,
    checked INTEGER NOT NULL,
    visibility_generation INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (authority, public_id),
    UNIQUE (authority, registration)
);
CREATE UNIQUE INDEX instances_endpoint
    ON instances(authority, product_key, endpoint_fingerprint);
CREATE INDEX instances_checked ON instances(authority, checked);

CREATE TABLE sessions (
    authority TEXT NOT NULL,
    public_id TEXT NOT NULL,
    registration TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    native_id TEXT NOT NULL,
    title TEXT NOT NULL,
    cwd TEXT,
    active INTEGER NOT NULL,
    stale INTEGER NOT NULL,
    scope_store_id TEXT,
    scope_proved INTEGER NOT NULL,
    verified_target INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (authority, public_id),
    UNIQUE (authority, registration, native_id)
);
CREATE INDEX sessions_instance ON sessions(authority, registration, active);

CREATE TABLE approvals (
    authority TEXT NOT NULL,
    public_id TEXT NOT NULL,
    registration TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    public_session TEXT NOT NULL,
    native_session TEXT NOT NULL,
    native_turn TEXT,
    native_id TEXT NOT NULL,
    native_guard TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    call_id TEXT NOT NULL,
    reason TEXT NOT NULL,
    version INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    retired INTEGER NOT NULL,
    active INTEGER NOT NULL DEFAULT 1,
    decision TEXT,
    outcome TEXT,
    decided_at INTEGER,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (authority, public_id)
);
CREATE UNIQUE INDEX approvals_active_native
    ON approvals(authority, registration, incarnation, native_id) WHERE active = 1;
CREATE INDEX approvals_session ON approvals(authority, public_session);

CREATE TABLE questions (
    authority TEXT NOT NULL,
    public_id TEXT NOT NULL,
    registration TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    public_session TEXT NOT NULL,
    native_session TEXT NOT NULL,
    native_turn TEXT,
    native_id TEXT NOT NULL,
    native_guard TEXT NOT NULL,
    prompt TEXT NOT NULL,
    options TEXT NOT NULL,
    allows_free_text INTEGER NOT NULL,
    answers INTEGER,
    version INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    retired INTEGER NOT NULL,
    active INTEGER NOT NULL DEFAULT 1,
    answered_at INTEGER,
    outcome TEXT,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (authority, public_id)
);
CREATE UNIQUE INDEX questions_active_native
    ON questions(authority, registration, incarnation, native_id) WHERE active = 1;
CREATE INDEX questions_session ON questions(authority, public_session);

CREATE TABLE journal (
    authority TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    digest TEXT NOT NULL,
    kind TEXT NOT NULL,
    instance_public TEXT,
    public_session TEXT,
    incarnation TEXT,
    state TEXT NOT NULL,
    code TEXT,
    detail TEXT,
    result TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (authority, grant_id, operation_id)
);
CREATE INDEX journal_operation ON journal(authority, operation_id);

CREATE TABLE attachments (
    authority TEXT NOT NULL,
    handle TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    registration TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    public_session TEXT NOT NULL,
    native_handle TEXT NOT NULL,
    generation INTEGER NOT NULL,
    open INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (authority, handle)
);

CREATE TABLE store_consent (
    authority TEXT NOT NULL,
    store_id TEXT NOT NULL,
    granted INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (authority, store_id)
);
"#;

/// Transport peer keys are the exact Noise public keys of authorized devices.
/// They are separate from the grant's digest reference because Noise needs the
/// full key at handshake time.
pub(super) const SCHEMA_V2: &str = "
CREATE TABLE IF NOT EXISTS transport_peers (
    authority TEXT NOT NULL,
    device_id TEXT NOT NULL,
    public_key BLOB NOT NULL,
    grant_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (authority, device_id)
);
";

/// Uploaded attachment objects, keyed by the Host cache key. The key is sealed
/// by the Host identity, so losing the identity makes cached objects unusable
/// instead of exposing them.
pub(super) const SCHEMA_V3: &str = "
CREATE TABLE IF NOT EXISTS attachment_objects (
    authority TEXT NOT NULL,
    cache_key TEXT NOT NULL,
    metadata BLOB NOT NULL,
    key_sealed BLOB NOT NULL,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (authority, cache_key)
);
CREATE INDEX IF NOT EXISTS attachment_objects_expiry
    ON attachment_objects(authority, expires_at);
";

/// Attachment object generations. A cache row is only valid for the exact
/// Access object it was written for, so invalidation can never delete a newer
/// row that replaced a stale one.
pub(super) const SCHEMA_V4: &str = "
ALTER TABLE attachment_objects ADD COLUMN object_id TEXT NOT NULL DEFAULT '';
ALTER TABLE attachment_objects ADD COLUMN device_id TEXT NOT NULL DEFAULT '';
ALTER TABLE attachment_objects ADD COLUMN session_id TEXT NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS attachment_objects_object
    ON attachment_objects(authority, object_id);
CREATE INDEX IF NOT EXISTS attachment_objects_session
    ON attachment_objects(authority, session_id);
CREATE INDEX IF NOT EXISTS attachment_objects_device
    ON attachment_objects(authority, device_id);
";

/// Authoritative device revocations replayed by Access after a WebSocket connect.
///
/// A row records the revoked Device and the exact grant generation, so a later
/// replay at an older generation cannot roll the fence back. The record is
/// authority-scoped and survives a Host restart.
pub(super) const SCHEMA_V5: &str = "
CREATE TABLE IF NOT EXISTS applied_revocations (
    authority TEXT NOT NULL,
    device_id TEXT NOT NULL,
    grant_generation INTEGER NOT NULL,
    replay_id TEXT NOT NULL DEFAULT '',
    revoked_at INTEGER NOT NULL,
    applied_at INTEGER NOT NULL,
    PRIMARY KEY (authority, device_id)
);
";

/// The grant generation this Host actually installed for a Device.
///
/// A revocation notice only revokes the generation it names. Recording the
/// installed generation lets a delayed replay of an older notice be
/// acknowledged without tearing down a newer grant created by re-pairing.
/// The value only moves forward, so a stale handshake cannot lower it.
pub(super) const SCHEMA_V6: &str = "
CREATE TABLE IF NOT EXISTS installed_grant_generations (
    authority TEXT NOT NULL,
    device_id TEXT NOT NULL,
    grant_generation INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (authority, device_id)
);
";

/// Append a SQLite suffix without replacing the database extension.
const SCHEMA_V9: &str = "
CREATE TABLE retained_transport_peers (
    authority TEXT NOT NULL,
    grant_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    public_key BLOB NOT NULL CHECK (length(public_key) = 1984),
    PRIMARY KEY (authority, grant_id)
);
CREATE TRIGGER retain_deleted_transport_peer
BEFORE DELETE ON transport_peers WHEN length(OLD.public_key) = 1984
BEGIN
    INSERT OR IGNORE INTO retained_transport_peers VALUES
        (OLD.authority, OLD.grant_id, OLD.device_id, OLD.public_key);
END;
CREATE TRIGGER retain_replaced_transport_peer
BEFORE UPDATE OF grant_id ON transport_peers
WHEN OLD.grant_id <> NEW.grant_id AND length(OLD.public_key) = 1984
BEGIN
    INSERT OR IGNORE INTO retained_transport_peers VALUES
        (OLD.authority, OLD.grant_id, OLD.device_id, OLD.public_key);
END;
";

const SCHEMA_V7: &str = r#"
CREATE TABLE agents (
    authority_id TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    product TEXT NOT NULL,
    agent_key TEXT NOT NULL,
    name TEXT NOT NULL,
    profile TEXT NOT NULL,
    locator TEXT,
    current_instance_id TEXT,
    current_endpoint TEXT,
    started_at INTEGER,
    last_seen_at INTEGER,
    state TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    registration TEXT NOT NULL,
    endpoint_fingerprint TEXT,
    store_kind TEXT NOT NULL,
    store_id TEXT,
    store_opt_in INTEGER NOT NULL,
    capabilities TEXT NOT NULL,
    checked INTEGER NOT NULL,
    visibility_generation INTEGER NOT NULL,
    PRIMARY KEY (authority_id, agent_id),
    UNIQUE (authority_id, product, agent_key),
    UNIQUE (authority_id, name),
    UNIQUE (authority_id, registration)
);
CREATE INDEX agents_checked ON agents(authority_id, checked);
"#;

impl Store {
    pub(super) fn migrate(&self) -> StoreResult<()> {
        let mut conn = self.lock();
        let found: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(StoreError::SchemaTooNew {
                found,
                supported: SCHEMA_VERSION,
            });
        }
        if found < SCHEMA_VERSION {
            if (1..7).contains(&found) {
                backup_legacy_database(&conn, &self.path, found)?;
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let found: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if found < 1 {
                tx.execute_batch(SCHEMA_V1)?;
            }
            if found < 2 {
                tx.execute_batch(SCHEMA_V2)?;
            }
            if found < 3 {
                tx.execute_batch(SCHEMA_V3)?;
            }
            if found < 4 {
                tx.execute_batch(SCHEMA_V4)?;
            }
            if found < 5 {
                tx.execute_batch(SCHEMA_V5)?;
            }
            if found < 6 {
                tx.execute_batch(SCHEMA_V6)?;
            }
            if found < 7 {
                migrate_agents(&tx)?;
            }
            if found < 8 {
                presence::migrate(&tx)?;
            }
            if found < 9 {
                tx.execute_batch(SCHEMA_V9)?;
            }
            if found < 10 {
                presence::migrate_hybrid_claims(&tx)?;
            }
            if found < 11 {
                tx.execute_batch(r#"
                    ALTER TABLE sessions ADD COLUMN parent_session_id TEXT;
                    WITH forks AS (
                        SELECT authority, public_session AS parent,
                            json_extract(CASE WHEN json_valid(result) THEN result ELSE '{}' END, '$.session_id') AS child,
                            created_at
                        FROM journal WHERE kind = 'fork' AND state = 'confirmed'
                    )
                    UPDATE sessions AS child SET parent_session_id = (
                        SELECT parent.public_id FROM forks
                        JOIN sessions AS parent ON parent.authority = forks.authority AND parent.public_id = forks.parent
                        WHERE forks.authority = child.authority AND forks.child = child.public_id
                            AND parent.registration = child.registration AND parent.public_id <> child.public_id
                        ORDER BY forks.created_at LIMIT 1
                    ) WHERE (child.authority, child.public_id) IN (SELECT authority, child FROM forks);
                "#)?;
            }
            if found < 12 {
                let mut stmt = tx.prepare("PRAGMA table_info(sessions)")?;
                let columns: Vec<String> = stmt
                    .query_map([], |row| row.get(1))?
                    .collect::<Result<_, _>>()?;
                drop(stmt);
                if !columns.iter().any(|name| name == "running") {
                    tx.execute(
                        "ALTER TABLE sessions ADD COLUMN running INTEGER NOT NULL DEFAULT 0",
                        [],
                    )?;
                }
                if !columns.iter().any(|name| name == "queued_prompts") {
                    tx.execute(
                        "ALTER TABLE sessions ADD COLUMN queued_prompts INTEGER NOT NULL DEFAULT 0",
                        [],
                    )?;
                }
            }
            if found < 13 {
                let mut stmt = tx.prepare("PRAGMA table_info(sessions)")?;
                let columns: Vec<String> = stmt
                    .query_map([], |row| row.get(1))?
                    .collect::<Result<_, _>>()?;
                drop(stmt);
                if !columns.iter().any(|name| name == "archived") {
                    tx.execute(
                        "ALTER TABLE sessions ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
                        [],
                    )?;
                }
            }
            if found < 14 {
                // Older builds wrote every confirmed result, including
                // conversation pages, queue text and attachment bytes, into
                // journal.result. Scrub every non-control row while keeping
                // recovery results for the explicit control allowlist.
                let placeholders = vec!["?"; crate::types::DURABLE_RESULT_KINDS.len()].join(", ");
                let sql = format!(
                    "UPDATE journal SET result = NULL
                     WHERE result IS NOT NULL AND kind NOT IN ({placeholders})"
                );
                tx.execute(
                    &sql,
                    rusqlite::params_from_iter(crate::types::DURABLE_RESULT_KINDS.iter().copied()),
                )?;
            }
            if found < 15 {
                let mut stmt = tx.prepare("PRAGMA table_info(sessions)")?;
                let columns: Vec<String> = stmt
                    .query_map([], |row| row.get(1))?
                    .collect::<Result<_, _>>()?;
                drop(stmt);
                if !columns.iter().any(|name| name == "needs_confirmation") {
                    tx.execute(
                        "ALTER TABLE sessions ADD COLUMN needs_confirmation INTEGER NOT NULL DEFAULT 0",
                        [],
                    )?;
                }
            }
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Current schema version recorded on disk.
    pub fn schema_version(&self) -> StoreResult<i64> {
        Ok(self
            .lock()
            .query_row("PRAGMA user_version", [], |row| row.get(0))?)
    }
}

fn backup_legacy_database(conn: &Connection, path: &Path, version: i64) -> StoreResult<()> {
    let backup_path = sqlite_sidecar(path, ".pre-agent-identity");
    let existing = if backup_path.exists() {
        existing_backup_state(&backup_path, version)?
    } else {
        ExistingBackup::Missing
    };
    let needs_build = match existing {
        ExistingBackup::Valid => false,
        // An older build created the final sidecar before `VACUUM INTO`
        // completed, so a crash/ENOSPC left an empty or partial file that
        // would otherwise fail every later startup. The live database is
        // still intact at the legacy version here, so rebuild from it.
        ExistingBackup::Missing | ExistingBackup::Interrupted => true,
        // A complete non-SQLite or wrong-version sidecar is a different backup
        // and must never be silently clobbered.
        ExistingBackup::Invalid => {
            return Err(StoreError::Corrupt(
                "migration backup failed integrity verification".into(),
            ))
        }
    };
    if needs_build {
        let token = crate::util::random_bytes(8)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let temp_path = sqlite_sidecar(path, &format!(".pre-agent-identity.{token}.tmp"));
        let built = (|| -> StoreResult<()> {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
                .map_err(|_| {
                    StoreError::Corrupt("could not create private migration backup".into())
                })?;
            secure_state_file(&temp_path)?;
            let temp_text = temp_path.to_str().ok_or_else(|| {
                StoreError::Corrupt("migration backup path cannot be represented".into())
            })?;
            conn.execute("VACUUM INTO ?1", [temp_text])?;
            if !backup_verifies(&temp_path, version) {
                return Err(StoreError::Corrupt(
                    "migration backup failed integrity verification".into(),
                ));
            }
            // Publish only a complete, verified snapshot. A crash before this
            // rename leaves the final path untouched (or the old interrupted
            // sidecar, which the next startup recovers again).
            #[cfg(windows)]
            if backup_path.exists() {
                std::fs::remove_file(&backup_path).map_err(|_| {
                    StoreError::Corrupt("could not publish private migration backup".into())
                })?;
            }
            std::fs::rename(&temp_path, &backup_path).map_err(|_| {
                StoreError::Corrupt("could not publish private migration backup".into())
            })?;
            secure_state_file(&backup_path)?;
            Ok(())
        })();
        if let Err(error) = built {
            let _ = std::fs::remove_file(&temp_path);
            return Err(error);
        }
    }
    Ok(())
}

/// State of a pre-migration sidecar found at the final backup path.
enum ExistingBackup {
    /// No sidecar yet: this is the first migration attempt.
    Missing,
    /// Complete SQLite snapshot at the expected legacy schema version.
    Valid,
    /// Zero-length, truncated, or otherwise incomplete SQLite artifact from an
    /// interrupted backup creation. Safe to rebuild from the intact legacy DB.
    Interrupted,
    /// Complete non-SQLite file or a SQLite database from a different schema
    /// version. Never overwrite it: it is not our interrupted snapshot.
    Invalid,
}

fn existing_backup_state(backup_path: &Path, version: i64) -> StoreResult<ExistingBackup> {
    use std::io::Read;
    const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";
    let mut file = std::fs::File::open(backup_path)
        .map_err(|_| StoreError::Corrupt("could not read private migration backup".into()))?;
    let mut bytes = Vec::with_capacity(SQLITE_MAGIC.len());
    file.by_ref()
        .take(SQLITE_MAGIC.len() as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| StoreError::Corrupt("could not read private migration backup".into()))?;
    if bytes.is_empty() {
        return Ok(ExistingBackup::Interrupted);
    }
    let looks_like_sqlite = if bytes.len() >= SQLITE_MAGIC.len() {
        &bytes[..SQLITE_MAGIC.len()] == SQLITE_MAGIC
    } else {
        SQLITE_MAGIC.starts_with(&bytes)
    };
    if !looks_like_sqlite {
        return Ok(ExistingBackup::Invalid);
    }
    // A file with the SQLite header that cannot be opened or queried is the
    // partial output of an interrupted VACUUM INTO; rebuild it from the live
    // database rather than treating it as an operator-supplied backup.
    let Ok(backup) =
        Connection::open_with_flags(backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return Ok(ExistingBackup::Interrupted);
    };
    let Ok(found) = backup.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)) else {
        return Ok(ExistingBackup::Interrupted);
    };
    let findings = match backup
        .prepare("PRAGMA integrity_check")
        .and_then(|mut check| {
            check
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        }) {
        Ok(findings) => findings,
        Err(_) => return Ok(ExistingBackup::Interrupted),
    };
    if found == version && findings.as_slice() == ["ok"] {
        return Ok(ExistingBackup::Valid);
    }
    if found != 0 && found != version {
        // A complete database from another schema version is a real mismatch,
        // not an interrupted empty/partial snapshot.
        return Ok(ExistingBackup::Invalid);
    }
    Ok(ExistingBackup::Interrupted)
}

fn backup_verifies(backup_path: &Path, version: i64) -> bool {
    let Ok(backup) =
        Connection::open_with_flags(backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let Ok(found) = backup.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)) else {
        return false;
    };
    let Ok(mut check) = backup.prepare("PRAGMA integrity_check") else {
        return false;
    };
    let Ok(findings) = check
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
    else {
        return false;
    };
    found == version && findings.as_slice() == ["ok"]
}

fn migrate_agents(tx: &Transaction<'_>) -> StoreResult<()> {
    tx.execute_batch(SCHEMA_V7)?;
    let mut select = tx.prepare(
        "SELECT authority, public_id, registration, product_key, label FROM instances
         ORDER BY created_at, authority, public_id",
    )?;
    let rows = select.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    for row in rows {
        let (authority, agent_id, registration, product, label) = row?;
        let hint = if product == "dsh" {
            label
                .strip_prefix("DSH · ")
                .unwrap_or(&label)
                .split(" · ")
                .next()
                .unwrap_or_default()
        } else {
            label.strip_prefix("Codex · ").unwrap_or(&label)
        };
        // Legacy databases have only a product key. Preserve the display
        // prefix used by the historical migration even with no adapters loaded.
        let display_name = match product.as_str() {
            "dsh" => "DSH",
            "codex" => "Codex",
            other => other,
        };
        let name = allocate_agent_name(tx, &authority, display_name, hint)?;
        tx.execute(
            "INSERT INTO agents (authority_id, agent_id, product, agent_key, name, profile,
               last_seen_at, state, created_at, registration, store_kind, store_id, store_opt_in,
               capabilities, checked, visibility_generation)
             SELECT authority, public_id, product_key, ?3, ?4, ?5, updated_at, 'offline',
                    created_at, registration, store_kind, store_id, store_opt_in, capabilities,
                    checked, visibility_generation
               FROM instances WHERE authority = ?1 AND public_id = ?2",
            params![
                authority,
                agent_id,
                format!("legacy:{registration}"),
                name,
                display_segment(hint)
            ],
        )?;
    }
    drop(select);
    tx.execute_batch(
        "ALTER TABLE sessions ADD COLUMN agent_id TEXT NOT NULL DEFAULT '';
         UPDATE sessions SET stale = 1, agent_id = COALESCE((
             SELECT agent_id FROM agents
             WHERE authority_id = sessions.authority AND registration = sessions.registration
         ), '');
         DROP TABLE instances;",
    )?;
    Ok(())
}

pub(super) fn sqlite_sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    std::path::PathBuf::from(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OperationKind;

    #[test]
    fn migration_scrubs_content_bearing_journal_results() {
        // Every durable control kind may keep a recovery result, and every
        // non-control kind (plus an unknown future wire code) may have carried
        // content in an older journal. The expectation is stated explicitly
        // instead of being read from the allowlist, so a scrub written as a
        // denylist of a few known query kinds cannot pass while another
        // content-bearing kind survives.
        let control = [
            OperationKind::CreateSession,
            OperationKind::Fork,
            OperationKind::Send,
            OperationKind::Interrupt,
            OperationKind::SetModel,
            OperationKind::Approve,
            OperationKind::AnswerQuestion,
            OperationKind::QueueEdit,
            OperationKind::QueueRemove,
            OperationKind::QueuePromote,
            OperationKind::AttachmentOpen,
            OperationKind::AttachmentClose,
        ];
        let non_control = [
            OperationKind::ListInstances,
            OperationKind::ListSessions,
            OperationKind::ReadHistory,
            OperationKind::ReadMessageReply,
            OperationKind::ReadState,
            OperationKind::Wait,
            OperationKind::ReadModel,
            OperationKind::Watch,
            OperationKind::ListModels,
            OperationKind::QueueList,
            OperationKind::AttachmentPull,
            OperationKind::Unknown("future_query".into()),
        ];
        assert_eq!(control.len(), 12, "durable control kind matrix changed");
        assert_eq!(
            non_control.len(),
            12,
            "non-control kind matrix changed; classify the new kind here"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.sqlite");
        // Create the current schema, then rewind its ledger and seed rows as an
        // older build would have written them.
        drop(Store::open(&path).unwrap());
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", 13).unwrap();
            for (index, kind) in control.iter().chain(non_control.iter()).enumerate() {
                let operation_id = format!("op-{index}");
                let result = format!(r#"{{"secret":"content-{index}"}}"#);
                conn.execute(
                    "INSERT INTO journal(authority, grant_id, operation_id, digest, kind,
                                           state, result, created_at, updated_at)
                     VALUES ('auth', 'grant', ?1, 'digest', ?2, 'confirmed', ?3, 1, 1)",
                    rusqlite::params![operation_id, kind.wire_code(), result],
                )
                .unwrap();
            }
        }

        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let conn = store.lock();
        for (index, kind) in control.iter().enumerate() {
            let result: Option<String> = conn
                .query_row(
                    "SELECT result FROM journal WHERE operation_id = ?1",
                    [format!("op-{index}")],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                result,
                Some(format!(r#"{{"secret":"content-{index}"}}"#)),
                "control kind {} lost its recovery result across the journal migration",
                kind.wire_code()
            );
        }
        for (offset, kind) in non_control.iter().enumerate() {
            let operation = format!("op-{}", control.len() + offset);
            let result: Option<String> = conn
                .query_row(
                    "SELECT result FROM journal WHERE operation_id = ?1",
                    [&operation],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                result.is_none(),
                "non-control kind {} kept content across the journal migration: {result:?}",
                kind.wire_code()
            );
            let state: String = conn
                .query_row(
                    "SELECT state FROM journal WHERE operation_id = ?1",
                    [&operation],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                state,
                "confirmed",
                "the scrub must clear only the result column for {}",
                kind.wire_code()
            );
        }
        // The scrub nulls content; it never deletes the journal row or
        // rewrites the state/identity columns.
        let remaining: i64 = conn
            .query_row("SELECT count(*) FROM journal", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            remaining,
            (control.len() + non_control.len()) as i64,
            "the scrub removed journal rows instead of clearing their results"
        );
    }
}
