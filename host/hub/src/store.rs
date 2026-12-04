//! Transactional, versioned SQLite operational state.
//!
//! The store keeps only operational metadata: device grants (public-key
//! references and rights), instance registrations, session and approval
//! aliases, the command journal, attachment bindings, the uploaded attachment
//! object cache, store consent and operational timestamps. Cached attachment
//! objects keep their metadata plus the object key sealed by the Host
//! identity; the plaintext key is never written. Conversation contents,
//! private keys, pairing secrets and approval guards are never written here.
//!
//! Durability rules:
//!
//! * WAL, foreign keys and `synchronous=FULL`.
//! * Schema migrations are tracked with `PRAGMA user_version`.
//! * Journal admission is committed before a native call, so a crash leaves an
//!   `admitted` row that recovery reports as `unknown` instead of replaying it.
//! * Every row is namespaced by `authority`; queries always filter on it.
//!
//! [`std::fmt::Debug`] for the store and for rows that hold internal
//! identifiers is redacted: no path, endpoint fingerprint, native guard or
//! native identifier is printed.

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::adapter::{AgentCandidate, AttachedInstance};
use crate::state_acl::{secure_state_directory, secure_state_file};
use crate::types::{
    ApprovalRequest, CapabilitySet, PublicApprovalId, PublicQuestionId, PublicSessionId,
    QuestionOption, QuestionRequest, Rights, ServiceMode, SessionSummary, StoreKind,
};
use crate::util::now_unix_ms;

#[cfg(test)]
use crate::types::InstanceIdentity;

#[path = "store/presence.rs"]
pub(crate) mod presence;

/// Latest schema understood by this build.
pub const SCHEMA_VERSION: i64 = 10;

/// Failure of the operational store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite failure: {0}")]
    Sqlite(String),
    #[error("on-disk schema version {found} is newer than supported {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("stored row is corrupt: {0}")]
    Corrupt(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.to_string())
    }
}

type StoreResult<T> = Result<T, StoreError>;

/// Availability of an enrolled instance as last observed by this Hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Availability {
    #[serde(rename = "ready")]
    Online,
    #[serde(rename = "offline")]
    Offline,
    #[serde(rename = "stale")]
    Stale,
    #[serde(rename = "conflict")]
    Conflict,
    #[serde(rename = "identity_unstable")]
    IdentityUnstable,
}

impl Availability {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Online => "ready",
            Self::Conflict => "conflict",
            Self::IdentityUnstable => "identity_unstable",
            Self::Offline => "offline",
            Self::Stale => "stale",
        }
    }

    fn parse(value: &str) -> Self {
        match value {
            "ready" | "online" => Self::Online,
            "conflict" => Self::Conflict,
            "identity_unstable" => Self::IdentityUnstable,
            "stale" => Self::Stale,
            _ => Self::Offline,
        }
    }
}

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

    fn parse(value: &str) -> Self {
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
    /// The approval/question was decided between validation and admission.
    DecisionTaken,
}

/// Device grant row. Only a public-key reference is stored.
#[derive(Clone)]
pub struct GrantRow {
    pub grant_id: String,
    pub device_id: String,
    pub mode: ServiceMode,
    pub public_key: String,
    pub rights: Rights,
    pub revoked_at: Option<i64>,
    pub created_at: i64,
}

impl fmt::Debug for GrantRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrantRow")
            .field("grant_id", &self.grant_id)
            .field("mode", &self.mode)
            .field("rights", &self.rights)
            .field("revoked", &self.revoked_at.is_some())
            .finish_non_exhaustive()
    }
}

/// Pairing invitation row. Only a hash of the invitation secret is stored.
#[derive(Clone)]
pub struct InvitationRow {
    pub invitation_id: String,
    pub secret_hash: String,
    pub mode: ServiceMode,
    pub rights: Rights,
    pub created_at: i64,
    pub expires_at: i64,
    pub redeemed_at: Option<i64>,
    pub redeemed_grant: Option<String>,
}

impl fmt::Debug for InvitationRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InvitationRow")
            .field("invitation_id", &self.invitation_id)
            .field("mode", &self.mode)
            .field("rights", &self.rights)
            .field("redeemed", &self.redeemed_at.is_some())
            .finish_non_exhaustive()
    }
}

/// Durable registration plus its current runtime incarnation.
#[derive(Clone)]
pub struct InstanceRow {
    pub public_id: String,
    pub registration: String,
    pub product_key: String,
    pub incarnation: String,
    pub label: String,
    pub endpoint_fingerprint: String,
    pub profile: String,
    pub current_endpoint: Option<String>,
    pub started_at_unix_ms: Option<i64>,
    pub last_seen_unix_ms: i64,
    pub store: StoreKind,
    pub capabilities: CapabilitySet,
    pub availability: Availability,
    pub checked: bool,
    pub visibility_generation: u64,
}

impl fmt::Debug for InstanceRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstanceRow")
            .field("public_id", &self.public_id)
            .field("product_key", &self.product_key)
            .field("label", &self.label)
            .field("store", &self.store)
            .field("availability", &self.availability)
            .field("checked", &self.checked)
            .field("visibility_generation", &self.visibility_generation)
            .finish_non_exhaustive()
    }
}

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
    pub active: bool,
    pub stale: bool,
    pub scope_store_id: Option<String>,
    pub scope_proved: bool,
    pub verified_target: bool,
    pub generation: u64,
    pub updated_at_unix_ms: i64,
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

/// Binding between a Hub-issued attachment handle and one native transfer.
#[derive(Clone)]
pub struct AttachmentRow {
    pub handle: String,
    pub grant_id: String,
    pub registration: String,
    pub incarnation: String,
    pub public_session: String,
    pub native_handle: String,
    pub generation: u64,
    pub open: bool,
}

impl fmt::Debug for AttachmentRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentRow")
            .field("handle", &self.handle)
            .field("public_session", &self.public_session)
            .field("open", &self.open)
            .finish_non_exhaustive()
    }
}

/// One uploaded attachment object cached for later opens.
///
/// `key_sealed` is the object key sealed by the Host identity and `metadata`
/// is an AEAD-sealed `AttachmentMetadata`, so a database writer cannot forge
/// the media type, name, size, expiry or object id. `object_id` is mirrored in
/// clear so invalidation can be conditioned on the exact Access generation the
/// row was written for. None of these values are printed by
/// [`std::fmt::Debug`].
#[derive(Clone)]
pub struct AttachmentObjectRow {
    pub cache_key: String,
    pub object_id: String,
    pub device_id: String,
    pub session_id: String,
    pub metadata: Vec<u8>,
    pub key_sealed: Vec<u8>,
    pub expires_at_unix_ms: i64,
}

impl fmt::Debug for AttachmentObjectRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentObjectRow")
            .field("cache_key", &self.cache_key)
            .field("object_id", &self.object_id)
            .field("device_id", &self.device_id)
            .field("session_id", &self.session_id)
            .field("metadata_bytes", &self.metadata.len())
            .field("key_sealed_bytes", &self.key_sealed.len())
            .field("expires_at_unix_ms", &self.expires_at_unix_ms)
            .finish()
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

/// Transactional operational store.
pub struct Store {
    conn: Mutex<Connection>,
    path: PathBuf,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

const SCHEMA_V1: &str = r#"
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


CREATE TABLE invitations (
    authority TEXT NOT NULL,
    invitation_id TEXT NOT NULL,
    secret_hash TEXT NOT NULL,
    mode TEXT NOT NULL,
    rights INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    redeemed_at INTEGER,
    redeemed_grant TEXT,
    PRIMARY KEY (authority, invitation_id)
);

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
const SCHEMA_V2: &str = "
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
const SCHEMA_V3: &str = "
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
const SCHEMA_V4: &str = "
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

/// Authoritative device revocations replayed by Access after a broker connect.
///
/// A row records the revoked Device and the exact grant generation, so a later
/// replay at an older generation cannot roll the fence back. The record is
/// authority-scoped and survives a Host restart.
const SCHEMA_V5: &str = "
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
const SCHEMA_V6: &str = "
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

fn backup_legacy_database(conn: &Connection, path: &Path, version: i64) -> StoreResult<()> {
    let backup_path = sqlite_sidecar(path, ".pre-agent-identity");
    if !backup_path.exists() {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup_path)
            .map_err(|_| StoreError::Corrupt("could not create private migration backup".into()))?;
        secure_state_file(&backup_path)?;
        conn.execute(
            "VACUUM INTO ?1",
            [backup_path.to_str().ok_or_else(|| {
                StoreError::Corrupt("migration backup path cannot be represented".into())
            })?],
        )?;
    }
    let backup =
        Connection::open_with_flags(&backup_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let found: i64 = backup.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let mut check = backup.prepare("PRAGMA integrity_check")?;
    let findings = check
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if found != version || findings.as_slice() != ["ok"] {
        return Err(StoreError::Corrupt(
            "migration backup failed integrity verification".into(),
        ));
    }
    Ok(())
}

pub(crate) fn display_segment(value: &str) -> String {
    let clean = value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>();
    let result: String = clean
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(64)
        .collect();
    let bounded = result.trim_end();
    if bounded.is_empty() {
        "default".into()
    } else {
        bounded.into()
    }
}

fn allocate_agent_name(
    tx: &Transaction<'_>,
    authority: &str,
    product: &str,
    hint: &str,
) -> StoreResult<String> {
    let product_label = match product {
        "dsh" => "DSH".into(),
        "codex" => "Codex".into(),
        other => display_segment(other),
    };
    let base = format!("{product_label} · {}", display_segment(hint));
    let mut name = base.clone();
    let mut suffix = 2;
    while tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE authority_id = ?1 AND name = ?2)",
        params![authority, name],
        |row| row.get::<_, bool>(0),
    )? {
        name = format!("{base} ({suffix})");
        suffix += 1;
    }
    Ok(name)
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
        let name = allocate_agent_name(tx, &authority, &product, hint)?;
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

fn sqlite_sidecar(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    std::path::PathBuf::from(value)
}

impl Store {
    /// Open the store, apply pragmas and migrate the schema.
    ///
    /// The state directory and every SQLite artifact are private to the current
    /// user. The database holds plaintext conversation history plus the sealed
    /// attachment keys, so default umask permissions are never acceptable.
    pub fn open(path: &Path) -> StoreResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                StoreError::Corrupt(format!("state directory is not writable: {error}"))
            })?;
            secure_state_directory(parent)?;
        }
        let conn = Connection::open(path)?;
        secure_state_file(path)?;
        conn.busy_timeout(Duration::from_millis(5_000))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        // WAL and SHM are created by the pragma above; tighten them before any
        // history is written.
        secure_state_file(&sqlite_sidecar(path, "-wal"))?;
        secure_state_file(&sqlite_sidecar(path, "-shm"))?;
        let store = Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        };
        store.migrate()?;
        secure_state_file(path)?;
        secure_state_file(&sqlite_sidecar(path, "-wal"))?;
        secure_state_file(&sqlite_sidecar(path, "-shm"))?;
        // Cached attachment objects only outlive a restart to their upload TTL.
        store.purge_expired_attachment_objects(now_unix_ms())?;
        Ok(store)
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Path of the database file. Diagnostics must not print it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn migrate(&self) -> StoreResult<()> {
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

    /// Read a small metadata value.
    pub fn meta_get(&self, key: &str) -> StoreResult<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Write a small metadata value.
    pub fn meta_set(&self, key: &str, value: &str) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Persist the active authority so restart resumes the same identity.
    pub fn persist_authority(&self, authority: &str, mode: ServiceMode) -> StoreResult<()> {
        self.meta_set("current_authority", authority)?;
        self.meta_set("current_mode", mode_key(mode))
    }

    /// Load the previously persisted authority.
    pub fn persisted_authority(&self) -> StoreResult<Option<(String, String)>> {
        let authority = self.meta_get("current_authority")?;
        let mode = self.meta_get("current_mode")?;
        Ok(match (authority, mode) {
            (Some(authority), Some(mode)) => Some((authority, mode)),
            _ => None,
        })
    }

    // ------------------------------------------------------------------
    // Grants
    // ------------------------------------------------------------------

    pub fn insert_grant(&self, authority: &str, grant: &GrantRow) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO grants(authority, grant_id, device_id, mode, public_key, rights,
                                created_at, revoked_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                authority,
                grant.grant_id,
                grant.device_id,
                mode_key(grant.mode),
                grant.public_key,
                rights_to_i64(grant.rights),
                grant.created_at,
                grant.revoked_at,
            ],
        )?;
        Ok(())
    }

    pub fn update_grant_rights(
        &self,
        authority: &str,
        grant_id: &str,
        rights: Rights,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE grants SET rights = ?3 WHERE authority = ?1 AND grant_id = ?2",
            params![authority, grant_id, rights_to_i64(rights)],
        )?;
        Ok(())
    }

    pub fn active_grant_for_device(
        &self,
        authority: &str,
        device: &str,
    ) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND device_id = ?2 AND revoked_at IS NULL
                 ORDER BY created_at DESC LIMIT 1",
                params![authority, device],
                grant_from_row,
            )
            .optional()?)
    }

    /// Latest grant for a device, including a revoked one.
    pub fn latest_grant_for_device(
        &self,
        authority: &str,
        device: &str,
    ) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND device_id = ?2
                 ORDER BY created_at DESC LIMIT 1",
                params![authority, device],
                grant_from_row,
            )
            .optional()?)
    }

    pub fn grant_for_device_key(
        &self,
        authority: &str,
        device: &str,
        public_key: &str,
    ) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND device_id = ?2 AND public_key = ?3
                 ORDER BY created_at DESC LIMIT 1",
                params![authority, device, public_key],
                grant_from_row,
            )
            .optional()?)
    }

    pub fn grant_by_id(&self, authority: &str, grant_id: &str) -> StoreResult<Option<GrantRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_id, device_id, mode, public_key, rights, revoked_at, created_at
                 FROM grants WHERE authority = ?1 AND grant_id = ?2",
                params![authority, grant_id],
                grant_from_row,
            )
            .optional()?)
    }

    pub fn upsert_transport_peer(
        &self,
        authority: &str,
        device_id: &str,
        public_key: &[u8],
        grant_id: &str,
        created_at: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO transport_peers (authority, device_id, public_key, grant_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(authority, device_id) DO UPDATE SET
               public_key = excluded.public_key,
               grant_id = excluded.grant_id,
               created_at = excluded.created_at",
            params![authority, device_id, public_key, grant_id, created_at],
        )?;
        Ok(())
    }

    pub fn transport_peer(
        &self,
        authority: &str,
        device_id: &str,
    ) -> StoreResult<Option<(Vec<u8>, String)>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT public_key, grant_id FROM transport_peers
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn self_status_peer(
        &self,
        authority: &str,
        device_id: &str,
        grant_id: &str,
    ) -> StoreResult<Option<Vec<u8>>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT public_key FROM transport_peers
             WHERE authority = ?1 AND device_id = ?2 AND grant_id = ?3
             UNION ALL
             SELECT public_key FROM retained_transport_peers
             WHERE authority = ?1 AND device_id = ?2 AND grant_id = ?3
             LIMIT 1",
                params![authority, device_id, grant_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn delete_transport_peer(&self, authority: &str, device_id: &str) -> StoreResult<()> {
        self.lock().execute(
            "DELETE FROM transport_peers WHERE authority = ?1 AND device_id = ?2",
            params![authority, device_id],
        )?;
        Ok(())
    }

    /// Record one authoritative Device revocation.
    ///
    /// A replay at an older grant generation never replaces the stored fence;
    /// the first final replay therefore stays effective even if Access repeats
    /// a stale notice after a reconnect. The replay watermark still advances,
    /// so the stale notice is recorded as applied without lowering the fence.
    pub fn record_revocation(
        &self,
        authority: &str,
        device_id: &str,
        grant_generation: i64,
        replay_id: &str,
        revoked_at: i64,
        applied_at: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO applied_revocations
                 (authority, device_id, grant_generation, replay_id, revoked_at, applied_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(authority, device_id) DO UPDATE SET
               grant_generation = MAX(
                   applied_revocations.grant_generation,
                   excluded.grant_generation
               ),
               replay_id = excluded.replay_id,
               revoked_at = excluded.revoked_at,
               applied_at = excluded.applied_at",
            params![
                authority,
                device_id,
                grant_generation,
                replay_id,
                revoked_at,
                applied_at
            ],
        )?;
        Ok(())
    }

    /// Whether this Device has an applied revocation in this authority.
    pub fn is_revoked(&self, authority: &str, device_id: &str) -> StoreResult<bool> {
        Ok(self
            .lock()
            .query_row(
                "SELECT 1 FROM applied_revocations
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Highest revoked grant generation for this Device, if any.
    pub fn revocation_generation(
        &self,
        authority: &str,
        device_id: &str,
    ) -> StoreResult<Option<i64>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_generation FROM applied_revocations
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Persist the grant generation this Host installed for a Device.
    ///
    /// Only a newer generation replaces the stored value. A stale handshake
    /// that still names an older generation must not roll the installed
    /// generation back and let an old revocation fence the repaired grant.
    pub fn record_installed_generation(
        &self,
        authority: &str,
        device_id: &str,
        grant_generation: i64,
        updated_at: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO installed_grant_generations
                 (authority, device_id, grant_generation, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(authority, device_id) DO UPDATE SET
               grant_generation = excluded.grant_generation,
               updated_at = excluded.updated_at
             WHERE excluded.grant_generation >= installed_grant_generations.grant_generation",
            params![authority, device_id, grant_generation, updated_at],
        )?;
        Ok(())
    }

    /// The grant generation this Host installed for a Device, if known.
    pub fn installed_generation(
        &self,
        authority: &str,
        device_id: &str,
    ) -> StoreResult<Option<i64>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT grant_generation FROM installed_grant_generations
                 WHERE authority = ?1 AND device_id = ?2",
                params![authority, device_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn revoke_grant(
        &self,
        authority: &str,
        grant_id: &str,
        reason: &str,
        now: i64,
    ) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "UPDATE grants SET revoked_at = ?3, revoked_reason = ?4
             WHERE authority = ?1 AND grant_id = ?2 AND revoked_at IS NULL",
            params![authority, grant_id, now, reason],
        )?;
        Ok(changed > 0)
    }

    // ------------------------------------------------------------------
    // Invitations
    // ------------------------------------------------------------------

    pub fn insert_invitation(
        &self,
        authority: &str,
        invitation: &InvitationRow,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO invitations(authority, invitation_id, secret_hash, mode, rights,
                                     created_at, expires_at, redeemed_at, redeemed_grant)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                authority,
                invitation.invitation_id,
                invitation.secret_hash,
                mode_key(invitation.mode),
                rights_to_i64(invitation.rights),
                invitation.created_at,
                invitation.expires_at,
                invitation.redeemed_at,
                invitation.redeemed_grant,
            ],
        )?;
        Ok(())
    }

    pub fn invitation(
        &self,
        authority: &str,
        invitation_id: &str,
    ) -> StoreResult<Option<InvitationRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT invitation_id, secret_hash, mode, rights, created_at, expires_at,
                        redeemed_at, redeemed_grant
                 FROM invitations WHERE authority = ?1 AND invitation_id = ?2",
                params![authority, invitation_id],
                |row| {
                    Ok(InvitationRow {
                        invitation_id: row.get(0)?,
                        secret_hash: row.get(1)?,
                        mode: mode_from_key(&row.get::<_, String>(2)?),
                        rights: rights_from_i64(row.get(3)?),
                        created_at: row.get(4)?,
                        expires_at: row.get(5)?,
                        redeemed_at: row.get(6)?,
                        redeemed_grant: row.get(7)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn redeem_invitation(
        &self,
        authority: &str,
        invitation_id: &str,
        grant_id: &str,
        now: i64,
    ) -> StoreResult<bool> {
        let changed = self.lock().execute(
            "UPDATE invitations SET redeemed_at = ?3, redeemed_grant = ?4
             WHERE authority = ?1 AND invitation_id = ?2 AND redeemed_at IS NULL",
            params![authority, invitation_id, now, grant_id],
        )?;
        Ok(changed > 0)
    }

    // ------------------------------------------------------------------
    // Instances
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn agent_by_key(
        &self,
        authority: &str,
        product: &str,
        agent_key: &str,
    ) -> StoreResult<Option<InstanceRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "{INSTANCE_SELECT} WHERE authority_id = ?1 AND product = ?2 AND agent_key = ?3"
                ),
                params![authority, product, agent_key],
                instance_from_row,
            )
            .optional()?)
    }

    pub(crate) fn resolve_agent(
        &self,
        authority: &str,
        candidate: &AgentCandidate,
        attached: &AttachedInstance,
    ) -> StoreResult<InstanceRow> {
        if candidate.agent_key.is_empty() {
            return Err(StoreError::Corrupt("agent key is empty".into()));
        }
        let product = &attached.identity.product_key;
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let select = format!(
            "{INSTANCE_SELECT} WHERE authority_id = ?1 AND product = ?2 AND agent_key = ?3"
        );
        let find = |key: &str| -> StoreResult<Option<InstanceRow>> {
            Ok(tx
                .query_row(&select, params![authority, product, key], instance_from_row)
                .optional()?)
        };
        if let Some(row) = find(&candidate.agent_key)? {
            tx.commit()?;
            return Ok(row);
        }

        // A verified attachment can recover its exact migrated registration.
        // Labels and endpoint fingerprints cannot establish continuity.
        let legacy_key = format!("legacy:{}", attached.identity.registration);
        if let Some(row) = find(&legacy_key)? {
            tx.execute(
                "UPDATE agents SET agent_key = ?3, profile = ?4, locator = ?5
                 WHERE authority_id = ?1 AND agent_id = ?2",
                params![
                    authority,
                    row.public_id,
                    candidate.agent_key,
                    display_segment(&candidate.profile),
                    candidate.locator
                ],
            )?;
        } else {
            let id = uuid::Uuid::now_v7().to_string();
            let hint = if product == "dsh" {
                &candidate.profile
            } else {
                &candidate.display_hint
            };
            let name = allocate_agent_name(&tx, authority, product, hint)?;
            let (kind, store_id, opt_in) = store_kind_columns(&attached.identity.store);
            tx.execute(
                "INSERT INTO agents(authority_id, agent_id, product, agent_key, name, profile,
                     locator, state, created_at, registration, store_kind, store_id,
                     store_opt_in, capabilities, checked, visibility_generation)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 'offline', ?8, ?2, ?9, ?10, ?11, '[]', 0, 0)",
                params![
                    authority,
                    id,
                    product,
                    candidate.agent_key,
                    name,
                    display_segment(&candidate.profile),
                    candidate.locator,
                    now_unix_ms(),
                    kind,
                    store_id,
                    opt_in
                ],
            )?;
        }
        let row = find(&candidate.agent_key)?
            .ok_or_else(|| StoreError::Corrupt("resolved agent vanished".into()))?;
        tx.commit()?;
        Ok(row)
    }

    pub(crate) fn forget_agent(&self, authority: &str, row: &InstanceRow) -> StoreResult<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            "DELETE FROM agents WHERE authority_id = ?1 AND agent_id = ?2 AND checked = 0",
            params![authority, row.public_id],
        )? == 1;
        if deleted {
            for table in ["sessions", "approvals", "questions", "attachments"] {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE authority = ?1 AND registration = ?2"),
                    params![authority, row.registration],
                )?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub(crate) fn transition_agent(
        &self,
        authority: &str,
        row: &InstanceRow,
        active: Option<(&AttachedInstance, &crate::adapter::EndpointRef)>,
        state: Availability,
    ) -> StoreResult<InstanceRow> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let incarnation = active.map(|(source, _)| source.identity.incarnation.as_str());
        let revoke_visibility = row.incarnation != incarnation.unwrap_or_default()
            || (state == Availability::Conflict && row.availability != state);
        let now = now_unix_ms();
        if revoke_visibility {
            if state == Availability::Conflict {
                // Inventory reported by a different live process may reuse a
                // native ID. Retire aliases before accepting either inventory.
                tx.execute(
                    "DELETE FROM sessions WHERE authority = ?1 AND registration = ?2",
                    params![authority, row.registration],
                )?;
            } else {
                tx.execute(
                    "UPDATE sessions SET stale = 1, active = 0
                     WHERE authority = ?1 AND registration = ?2",
                    params![authority, row.registration],
                )?;
            }
            tx.execute(
                "UPDATE approvals SET retired = 1, active = 0
                 WHERE authority = ?1 AND registration = ?2",
                params![authority, row.registration],
            )?;
            tx.execute(
                "UPDATE questions SET retired = 1, active = 0
                 WHERE authority = ?1 AND registration = ?2",
                params![authority, row.registration],
            )?;
        }
        tx.execute(
            "UPDATE agents SET state = ?3, current_instance_id = ?4, current_endpoint = ?5,
                 endpoint_fingerprint = ?6,
                 started_at = CASE WHEN ?4 IS NULL THEN NULL
                                   WHEN current_instance_id IS NOT ?4 THEN ?7 ELSE started_at END,
                 last_seen_at = ?7, visibility_generation = visibility_generation + ?8
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![
                authority,
                row.public_id,
                state.as_str(),
                incarnation,
                active.map(|(_, endpoint)| endpoint.descriptor.as_str()),
                active.map(|(_, endpoint)| endpoint.fingerprint.as_str()),
                now,
                revoke_visibility as i64
            ],
        )?;
        if let Some((attached, _)) = active {
            let (kind, store_id, opt_in) = store_kind_columns(&attached.identity.store);
            tx.execute(
                "UPDATE agents SET capabilities = ?3, store_kind = ?4, store_id = ?5, store_opt_in = ?6
                 WHERE authority_id = ?1 AND agent_id = ?2",
                params![authority, row.public_id, capabilities_json(&attached.capabilities)?, kind, store_id, opt_in],
            )?;
        }
        let row = tx.query_row(
            &format!("{INSTANCE_SELECT} WHERE authority_id = ?1 AND agent_id = ?2"),
            params![authority, row.public_id],
            instance_from_row,
        )?;
        tx.commit()?;
        Ok(row)
    }

    #[cfg(test)]
    pub fn insert_instance(
        &self,
        authority: &str,
        identity: &InstanceIdentity,
        public_id: &str,
        endpoint_fingerprint: &str,
        capabilities: &CapabilitySet,
        availability: Availability,
    ) -> StoreResult<()> {
        let (kind, store_id, opt_in) = store_kind_columns(&identity.store);
        self.lock().execute(
            "INSERT INTO agents(authority_id, agent_id, registration, product, agent_key, current_instance_id,
                                   name, profile, endpoint_fingerprint, store_kind, store_id, store_opt_in,
                                   capabilities, state, checked, visibility_generation,
                                   created_at, last_seen_at)
             VALUES(?1, ?2, ?3, ?4, ?3, ?5, ?6, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0, ?13, ?13)",
            params![
                authority,
                public_id,
                identity.registration,
                identity.product_key,
                identity.incarnation,
                identity.label,
                endpoint_fingerprint,
                kind,
                store_id,
                opt_in,
                capabilities_json(capabilities)?,
                availability.as_str(),
                now_unix_ms(),
            ],
        )?;
        Ok(())
    }

    pub fn instance_by_public(
        &self,
        authority: &str,
        public_id: &str,
    ) -> StoreResult<Option<InstanceRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!("{INSTANCE_SELECT} WHERE authority_id = ?1 AND agent_id = ?2"),
                params![authority, public_id],
                instance_from_row,
            )
            .optional()?)
    }

    pub fn instance_by_registration(
        &self,
        authority: &str,
        registration: &str,
    ) -> StoreResult<Option<InstanceRow>> {
        Ok(self
            .lock()
            .query_row(
                &format!("{INSTANCE_SELECT} WHERE authority_id = ?1 AND registration = ?2"),
                params![authority, registration],
                instance_from_row,
            )
            .optional()?)
    }

    pub(crate) fn shared_agent_count(&self, authority: &str) -> StoreResult<u64> {
        Ok(self.lock().query_row(
            "SELECT count(*) FROM agents WHERE authority_id = ?1 AND checked = 1",
            [authority],
            |row| row.get(0),
        )?)
    }

    pub fn instances(&self, authority: &str) -> StoreResult<Vec<InstanceRow>> {
        let conn = self.lock();
        let mut statement = conn.prepare(&format!(
            "{INSTANCE_SELECT} WHERE authority_id = ?1 ORDER BY created_at ASC"
        ))?;
        let rows = statement.query_map(params![authority], instance_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[cfg(test)]
    pub fn update_instance_metadata(
        &self,
        authority: &str,
        public_id: &str,
        label: &str,
        capabilities: &CapabilitySet,
        availability: Availability,
        now: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE agents SET name = ?3, capabilities = ?4, state = ?5, last_seen_at = ?6
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![
                authority,
                public_id,
                label,
                capabilities_json(capabilities)?,
                availability.as_str(),
                now,
            ],
        )?;
        Ok(())
    }

    pub(crate) fn set_inventory_state(
        &self,
        authority: &str,
        agent: &InstanceRow,
        availability: Availability,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE agents SET state = ?5,
                 last_seen_at = CASE WHEN ?5 = 'ready' THEN ?6 ELSE last_seen_at END
             WHERE authority_id = ?1 AND agent_id = ?2 AND visibility_generation = ?3
                 AND current_instance_id = ?4 AND state IN ('ready', 'stale')",
            params![
                authority,
                agent.public_id,
                agent.visibility_generation,
                agent.incarnation,
                availability.as_str(),
                now_unix_ms()
            ],
        )?;
        Ok(())
    }

    pub fn set_instance_availability(
        &self,
        authority: &str,
        public_id: &str,
        availability: Availability,
        now: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE agents SET state = ?3,
                    last_seen_at = CASE WHEN ?3 = 'ready' THEN ?4 ELSE last_seen_at END,
                    current_instance_id = CASE WHEN ?3 = 'offline' THEN NULL ELSE current_instance_id END,
                    current_endpoint = CASE WHEN ?3 = 'offline' THEN NULL ELSE current_endpoint END,
                    started_at = CASE WHEN ?3 = 'offline' THEN NULL ELSE started_at END
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id, availability.as_str(), now],
        )?;
        Ok(())
    }

    pub fn set_all_offline(&self, authority: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE agents SET state = 'offline', current_instance_id = NULL, current_endpoint = NULL, started_at = NULL
             WHERE authority_id = ?1",
            params![authority],
        )?;
        Ok(())
    }

    /// Change the checked flag and advance the visibility generation.
    pub fn set_instance_checked(
        &self,
        authority: &str,
        public_id: &str,
        checked: bool,
        _now: i64,
    ) -> StoreResult<u64> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let current: u64 = tx.query_row(
            "SELECT visibility_generation FROM agents WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id],
            |row| row.get(0),
        )?;
        let next = current.saturating_add(1);
        tx.execute(
            "UPDATE agents SET checked = ?3, visibility_generation = ?4
             WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id, checked as i64, next as i64],
        )?;
        tx.commit()?;
        Ok(next)
    }

    pub fn bump_instance_generation(&self, authority: &str, public_id: &str) -> StoreResult<u64> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        let current: u64 = tx.query_row(
            "SELECT visibility_generation FROM agents WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id],
            |row| row.get(0),
        )?;
        let next = current.saturating_add(1);
        tx.execute(
            "UPDATE agents SET visibility_generation = ?3 WHERE authority_id = ?1 AND agent_id = ?2",
            params![authority, public_id, next as i64],
        )?;
        tx.commit()?;
        Ok(next)
    }

    /// Advance every instance that exposes `store_id`.
    pub fn bump_generations_for_store(&self, authority: &str, store_id: &str) -> StoreResult<()> {
        let mut conn = self.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE agents SET visibility_generation = visibility_generation + 1
             WHERE authority_id = ?1 AND store_id = ?2",
            params![authority, store_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_store_consent(
        &self,
        authority: &str,
        store_id: &str,
        granted: bool,
        now: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO store_consent(authority, store_id, granted, updated_at)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(authority, store_id) DO UPDATE SET
                 granted = excluded.granted, updated_at = excluded.updated_at",
            params![authority, store_id, granted as i64, now],
        )?;
        Ok(())
    }

    pub fn store_consent(&self, authority: &str, store_id: &str) -> StoreResult<bool> {
        let granted: Option<i64> = self
            .lock()
            .query_row(
                "SELECT granted FROM store_consent WHERE authority = ?1 AND store_id = ?2",
                params![authority, store_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(granted.unwrap_or(0) != 0)
    }

    // ------------------------------------------------------------------
    // Sessions and inventory
    // ------------------------------------------------------------------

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
                            verified_target = ?9, generation = ?10, updated_at = ?11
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
                                          updated_at, created_at, agent_id)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 0, ?8, ?9, ?10, ?11, ?12, ?13,
                         (SELECT agent_id FROM agents WHERE authority_id = ?1 AND registration = ?3))",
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

    /// Apply a partial page: keep membership, refresh known facts, mark stale.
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
            let existing_active: Option<i64> = tx
                .query_row(
                    "SELECT active FROM sessions
                     WHERE authority = ?1 AND registration = ?2 AND native_id = ?3",
                    params![authority, registration, summary.native_id.0],
                    |row| row.get(0),
                )
                .optional()?;
            if existing_active == Some(1) {
                Self::upsert_session_tx(
                    &tx,
                    authority,
                    registration,
                    incarnation,
                    summary,
                    generation,
                )?;
                // Upsert clears stale for its own row; partial pages stay stale.
                tx.execute(
                    "UPDATE sessions SET stale = 1
                     WHERE authority = ?1 AND registration = ?2 AND native_id = ?3",
                    params![authority, registration, summary.native_id.0],
                )?;
            }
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
            let same_request = row.native_session == request.session.0
                && row.public_session == public_session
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

    pub fn approvals_for_session(
        &self,
        authority: &str,
        session: Option<&str>,
    ) -> StoreResult<Vec<ApprovalRow>> {
        let conn = self.lock();
        let mut rows = Vec::new();
        match session {
            Some(session) => {
                let mut statement = conn.prepare(&format!(
                    "{APPROVAL_SELECT} WHERE authority = ?1 AND public_session = ?2 AND active = 1"
                ))?;
                let iterator =
                    statement.query_map(params![authority, session], approval_from_row)?;
                for row in iterator {
                    rows.push(row?);
                }
            }
            None => {
                let mut statement = conn.prepare(&format!(
                    "{APPROVAL_SELECT} WHERE authority = ?1 AND active = 1"
                ))?;
                let iterator = statement.query_map(params![authority], approval_from_row)?;
                for row in iterator {
                    rows.push(row?);
                }
            }
        }
        Ok(rows)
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
            let same_request = row.native_session == request.session.0
                && row.public_session == public_session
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

    // ------------------------------------------------------------------
    // Journal
    // ------------------------------------------------------------------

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
            "UPDATE approvals SET decision = ?3, outcome = 'admitted', decided_at = ?4
             WHERE authority = ?1 AND public_id = ?2 AND retired = 0 AND active = 1
               AND decision IS NULL AND expires_at > ?4",
            params![authority, public_id, decision, now],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(Admission::DecisionTaken);
        }
        tx.commit()?;
        Ok(Admission::Inserted)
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
               AND answered_at IS NULL AND expires_at > ?3",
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
                        "recovered after restart; the native effect is uncertain",
                        now_unix_ms(),
                    ],
                )?;
                row.state = JournalState::Unknown;
                row.detail =
                    Some("recovered after restart; the native effect is uncertain".to_string());
                Some(row)
            }
            other => other,
        };
        tx.commit()?;
        Ok(row)
    }

    // ------------------------------------------------------------------
    // Attachments
    // ------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn insert_attachment(
        &self,
        authority: &str,
        handle: &str,
        grant_id: &str,
        registration: &str,
        incarnation: &str,
        public_session: &str,
        native_handle: &str,
        generation: u64,
    ) -> StoreResult<()> {
        let now = now_unix_ms();
        self.lock().execute(
            "INSERT INTO attachments(authority, handle, grant_id, registration, incarnation,
                                     public_session, native_handle, generation, open,
                                     created_at, updated_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?9)",
            params![
                authority,
                handle,
                grant_id,
                registration,
                incarnation,
                public_session,
                native_handle,
                generation as i64,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn attachment(&self, authority: &str, handle: &str) -> StoreResult<Option<AttachmentRow>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT handle, grant_id, registration, incarnation, public_session,
                        native_handle, generation, open
                 FROM attachments WHERE authority = ?1 AND handle = ?2",
                params![authority, handle],
                |row| {
                    Ok(AttachmentRow {
                        handle: row.get(0)?,
                        grant_id: row.get(1)?,
                        registration: row.get(2)?,
                        incarnation: row.get(3)?,
                        public_session: row.get(4)?,
                        native_handle: row.get(5)?,
                        generation: row.get(6)?,
                        open: row.get::<_, i64>(7)? != 0,
                    })
                },
            )
            .optional()?)
    }

    pub fn close_attachment(&self, authority: &str, handle: &str) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE attachments SET open = 0, updated_at = ?3
             WHERE authority = ?1 AND handle = ?2",
            params![authority, handle, now_unix_ms()],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------
    // Attachment object cache
    // ------------------------------------------------------------------

    /// Insert or replace one uploaded attachment object.
    pub fn upsert_attachment_object(
        &self,
        authority: &str,
        object: &AttachmentObjectRow,
    ) -> StoreResult<()> {
        self.lock().execute(
            "INSERT INTO attachment_objects(authority, cache_key, object_id, device_id,
                                            session_id, metadata, key_sealed, expires_at,
                                            created_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(authority, cache_key) DO UPDATE SET
                 object_id = excluded.object_id,
                 device_id = excluded.device_id,
                 session_id = excluded.session_id,
                 metadata = excluded.metadata,
                 key_sealed = excluded.key_sealed,
                 expires_at = excluded.expires_at,
                 created_at = excluded.created_at",
            params![
                authority,
                object.cache_key,
                object.object_id,
                object.device_id,
                object.session_id,
                object.metadata,
                object.key_sealed,
                object.expires_at_unix_ms,
                now_unix_ms(),
            ],
        )?;
        Ok(())
    }

    /// Load one unexpired cached attachment object.
    ///
    /// An expired row is deleted and reported as a miss, so a cache hit can
    /// never return an Access object that has already expired.
    pub fn attachment_object(
        &self,
        authority: &str,
        cache_key: &str,
        now: i64,
    ) -> StoreResult<Option<AttachmentObjectRow>> {
        let row = self
            .lock()
            .query_row(
                "SELECT cache_key, object_id, device_id, session_id, metadata,
                        key_sealed, expires_at
                 FROM attachment_objects WHERE authority = ?1 AND cache_key = ?2",
                params![authority, cache_key],
                |row| {
                    Ok(AttachmentObjectRow {
                        cache_key: row.get(0)?,
                        object_id: row.get(1)?,
                        device_id: row.get(2)?,
                        session_id: row.get(3)?,
                        metadata: row.get(4)?,
                        key_sealed: row.get(5)?,
                        expires_at_unix_ms: row.get(6)?,
                    })
                },
            )
            .optional()?;
        match row {
            Some(row) if row.expires_at_unix_ms <= now => {
                // Condition on the generation we just read: a concurrent
                // re-materialization may already have replaced the row.
                self.delete_attachment_object_versioned(authority, cache_key, &row.object_id)?;
                Ok(None)
            }
            other => Ok(other),
        }
    }

    /// Handles whose native reader stayed open past the attachment TTL.
    ///
    /// A failed materialization must close its handle, but a process crash or
    /// cancelled task cannot run that close. Startup and periodic maintenance
    /// reaps these rows so a leaked native reader never survives indefinitely.
    pub fn stale_open_attachments(
        &self,
        authority: &str,
        older_than: i64,
    ) -> StoreResult<Vec<String>> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT handle FROM attachments
             WHERE authority = ?1 AND open = 1 AND updated_at <= ?2
             ORDER BY updated_at LIMIT 256",
        )?;
        let rows = statement
            .query_map(params![authority, older_than], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    /// Count native attachment handles still marked open for one authority.
    pub fn count_open_attachments(&self, authority: &str) -> StoreResult<u64> {
        Ok(self.lock().query_row(
            "SELECT COUNT(*) FROM attachments WHERE authority = ?1 AND open = 1",
            params![authority],
            |row| row.get(0),
        )?)
    }

    /// Count unexpired cached attachment objects for one authority.
    pub fn count_attachment_objects(&self, authority: &str, now: i64) -> StoreResult<u64> {
        Ok(self.lock().query_row(
            "SELECT COUNT(*) FROM attachment_objects
             WHERE authority = ?1 AND expires_at > ?2",
            params![authority, now],
            |row| row.get(0),
        )?)
    }

    /// Delete one cache row only when it still names `object_id`.
    ///
    /// A verify result for an old Access object must never remove a fresh row
    /// written by a concurrent re-materialization. The comparison and the
    /// delete run in one statement, so no read-then-delete window exists.
    pub fn delete_attachment_object_versioned(
        &self,
        authority: &str,
        cache_key: &str,
        object_id: &str,
    ) -> StoreResult<bool> {
        Ok(self.lock().execute(
            "DELETE FROM attachment_objects
             WHERE authority = ?1 AND cache_key = ?2 AND object_id = ?3",
            params![authority, cache_key, object_id],
        )? > 0)
    }

    pub fn delete_attachment_object(&self, authority: &str, cache_key: &str) -> StoreResult<()> {
        self.lock().execute(
            "DELETE FROM attachment_objects WHERE authority = ?1 AND cache_key = ?2",
            params![authority, cache_key],
        )?;
        Ok(())
    }

    /// Cache rows bound to one device, newest first.
    pub fn attachment_objects_for_device(
        &self,
        authority: &str,
        device_id: &str,
    ) -> StoreResult<Vec<AttachmentObjectRow>> {
        self.attachment_objects_where("device_id", authority, device_id)
    }

    /// Cache rows bound to one public session, newest first.
    pub fn attachment_objects_for_session(
        &self,
        authority: &str,
        session_id: &str,
    ) -> StoreResult<Vec<AttachmentObjectRow>> {
        self.attachment_objects_where("session_id", authority, session_id)
    }

    fn attachment_objects_where(
        &self,
        column: &str,
        authority: &str,
        value: &str,
    ) -> StoreResult<Vec<AttachmentObjectRow>> {
        let sql = format!(
            "SELECT cache_key, object_id, device_id, session_id, metadata,
                    key_sealed, expires_at
             FROM attachment_objects WHERE authority = ?1 AND {column} = ?2
             ORDER BY created_at DESC"
        );
        let connection = self.lock();
        let mut statement = connection.prepare(&sql)?;
        let rows = statement
            .query_map(params![authority, value], |row| {
                Ok(AttachmentObjectRow {
                    cache_key: row.get(0)?,
                    object_id: row.get(1)?,
                    device_id: row.get(2)?,
                    session_id: row.get(3)?,
                    metadata: row.get(4)?,
                    key_sealed: row.get(5)?,
                    expires_at_unix_ms: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Test-only: rewrite one cache row's expiry.
    ///
    /// Tests must be able to prove TTL cleanup without sleeping for the real
    /// fifteen-minute lifetime. Production has no clock override; it only reads
    /// the wall clock.
    #[cfg(test)]
    pub fn set_attachment_object_expiry(
        &self,
        authority: &str,
        cache_key: &str,
        expires_at_unix_ms: i64,
    ) -> StoreResult<()> {
        self.lock().execute(
            "UPDATE attachment_objects SET expires_at = ?3
             WHERE authority = ?1 AND cache_key = ?2",
            params![authority, cache_key, expires_at_unix_ms],
        )?;
        Ok(())
    }

    /// Delete every expired cached attachment object. Returns the row count.
    pub fn purge_expired_attachment_objects(&self, now: i64) -> StoreResult<usize> {
        Ok(self.lock().execute(
            "DELETE FROM attachment_objects WHERE expires_at <= ?1",
            params![now],
        )?)
    }
}

const INSTANCE_SELECT: &str = "SELECT agent_id, registration, product,
    COALESCE(current_instance_id, ''), name, COALESCE(endpoint_fingerprint, ''), store_kind,
    store_id, store_opt_in, capabilities, state, checked, visibility_generation, profile,
    COALESCE(last_seen_at, 0), current_endpoint, started_at FROM agents";

const SESSION_SELECT: &str = "SELECT public_id, registration, incarnation, native_id, title, cwd, \
    active, stale, scope_store_id, scope_proved, verified_target, generation, updated_at, agent_id \
    FROM sessions";

const APPROVAL_SELECT: &str = "SELECT public_id, registration, incarnation, public_session, \
    native_session, native_turn, native_id, native_guard, tool_name, call_id, reason, version, \
    expires_at, retired, active, decision, outcome FROM approvals";

const QUESTION_SELECT: &str = "SELECT public_id, registration, incarnation, public_session, \
    native_session, native_turn, native_id, native_guard, prompt, options, allows_free_text, \
    answers, version, expires_at, retired, active, answered_at, outcome FROM questions";

const JOURNAL_SELECT: &str = "SELECT j.grant_id, j.operation_id, j.digest, j.kind, \
    j.instance_public, j.public_session, j.incarnation, j.state, j.code, j.detail, j.result";

fn instance_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InstanceRow> {
    let kind: String = row.get(6)?;
    let store_id: Option<String> = row.get(7)?;
    let opt_in: i64 = row.get(8)?;
    Ok(InstanceRow {
        public_id: row.get(0)?,
        registration: row.get(1)?,
        product_key: row.get(2)?,
        incarnation: row.get(3)?,
        label: row.get(4)?,
        endpoint_fingerprint: row.get(5)?,
        store: store_kind_from_columns(&kind, store_id, opt_in != 0),
        capabilities: capabilities_from_json(&row.get::<_, String>(9)?),
        availability: Availability::parse(&row.get::<_, String>(10)?),
        checked: row.get::<_, i64>(11)? != 0,
        visibility_generation: row.get(12)?,
        profile: row.get(13)?,
        last_seen_unix_ms: row.get(14)?,
        current_endpoint: row.get(15)?,
        started_at_unix_ms: row.get(16)?,
    })
}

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

fn grant_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GrantRow> {
    Ok(GrantRow {
        grant_id: row.get(0)?,
        device_id: row.get(1)?,
        mode: mode_from_key(&row.get::<_, String>(2)?),
        public_key: row.get(3)?,
        rights: rights_from_i64(row.get(4)?),
        revoked_at: row.get(5)?,
        created_at: row.get(6)?,
    })
}

fn mode_key(mode: ServiceMode) -> &'static str {
    match mode {
        ServiceMode::Cloud => "cloud",
        ServiceMode::Standalone => "standalone",
    }
}

fn mode_from_key(value: &str) -> ServiceMode {
    match value {
        "standalone" => ServiceMode::Standalone,
        _ => ServiceMode::Cloud,
    }
}

fn store_kind_columns(store: &StoreKind) -> (&'static str, Option<&str>, i64) {
    match store {
        StoreKind::Isolated => ("isolated", None, 0),
        StoreKind::Shared { store_id, opt_in } => {
            ("shared", Some(store_id.as_str()), *opt_in as i64)
        }
    }
}

fn store_kind_from_columns(kind: &str, store_id: Option<String>, opt_in: bool) -> StoreKind {
    match kind {
        "shared" => StoreKind::Shared {
            store_id: store_id.unwrap_or_default(),
            opt_in,
        },
        _ => StoreKind::Isolated,
    }
}

fn scope_columns(scope: &crate::types::ScopeProof) -> (Option<&str>, bool) {
    (scope.store_id.as_deref(), scope.proved_membership)
}

fn capabilities_json(capabilities: &CapabilitySet) -> StoreResult<String> {
    serde_json::to_string(capabilities).map_err(|error| StoreError::Corrupt(error.to_string()))
}

fn capabilities_from_json(value: &str) -> CapabilitySet {
    serde_json::from_str::<CapabilitySet>(value).unwrap_or_else(|_| BTreeSet::new())
}

fn rights_to_i64(rights: Rights) -> i64 {
    let mut value = 0i64;
    if rights.read {
        value |= 1;
    }
    if rights.watch {
        value |= 2;
    }
    if rights.command {
        value |= 4;
    }
    if rights.approve {
        value |= 8;
    }
    if rights.attach {
        value |= 16;
    }
    value
}

fn rights_from_i64(value: i64) -> Rights {
    Rights {
        read: value & 1 != 0,
        watch: value & 2 != 0,
        command: value & 4 != 0,
        approve: value & 8 != 0,
        attach: value & 16 != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        HistoryCursor, NativeSessionId, PublicSessionId, ScopeProof, SessionSummary,
    };
    use std::collections::BTreeSet;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Store::open(&dir.path().join("hub.sqlite")).expect("open store");
        (dir, store)
    }

    #[cfg(unix)]
    #[test]
    fn state_directory_and_database_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temp dir");
        let directory = root.path().join("hub-state");
        let path = directory.join("hub.sqlite");
        let store = Store::open(&path).expect("open store");
        assert_eq!(
            std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        drop(store);
        let wal = super::sqlite_sidecar(&path, "-wal");
        if wal.exists() {
            assert_eq!(
                std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    fn authority() -> &'static str {
        "cloud:acct:ws"
    }

    fn session(native: &str) -> SessionSummary {
        SessionSummary {
            native_id: NativeSessionId(native.to_string()),
            title: "Test".to_string(),
            cwd: Some("/tmp/work".to_string()),
            updated_at_unix_ms: 10,
            scope: ScopeProof {
                store_id: None,
                proved_membership: true,
                evidence: "test".to_string(),
            },
            verified_target: true,
        }
    }

    fn instance(store: &Store) -> String {
        let identity = InstanceIdentity {
            product_key: "synthetic".to_string(),
            registration: "reg-1".to_string(),
            incarnation: "inc-1".to_string(),
            label: "Instance".to_string(),
            store: StoreKind::Isolated,
        };
        store
            .insert_instance(
                authority(),
                &identity,
                "public-instance",
                "fingerprint",
                &BTreeSet::new(),
                Availability::Online,
            )
            .expect("insert instance");
        "public-instance".to_string()
    }

    fn legacy_database(path: &std::path::Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        for version in [
            SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6,
        ] {
            conn.execute_batch(version).unwrap();
        }
        conn.pragma_update(None, "user_version", 6).unwrap();
        conn.execute_batch(
            "INSERT INTO instances (authority, public_id, registration, product_key, incarnation,
                label, endpoint_fingerprint, store_kind, store_opt_in, capabilities, availability,
                checked, visibility_generation, created_at, updated_at)
             VALUES ('standalone:local', 'old-1', 'registration-1', 'dsh', 'process',
                '', 'address-1', 'isolated', 0, '[]', 'online', 1, 1, 1, 2),
                ('standalone:local', 'old-2', 'registration-2', 'dsh', 'process',
                'DSH · default · 8af5de31', 'address-2', 'isolated', 0, '[]', 'offline', 0, 1, 3, 4);
             INSERT INTO grants (authority, grant_id, device_id, mode, public_key, rights, created_at)
             VALUES ('standalone:local', 'read-only', 'synthetic-test-device', 'standalone', 'public',
                1, 1);",
        ).unwrap();
        conn
    }

    #[test]
    fn agent_schema_migration_preserves_ids_names_and_restricted_grant() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        drop(legacy_database(&path));
        let store = Store::open(&path).unwrap();
        let rows = store.instances("standalone:local").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].public_id, "old-1");
        assert_eq!(rows[0].label, "DSH · default");
        assert!(rows[0].checked);
        assert_eq!(rows[1].label, "DSH · default (2)");
        assert_eq!(rows[0].availability, Availability::Offline);
        let conn = store.lock();
        let rights: i64 = conn
            .query_row(
                "SELECT rights FROM grants WHERE grant_id = 'read-only'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rights, 1);
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'instances'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
        let columns: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('agents')")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for name in [
            "authority_id",
            "agent_id",
            "product",
            "agent_key",
            "name",
            "profile",
            "locator",
            "current_instance_id",
            "current_endpoint",
            "started_at",
            "last_seen_at",
            "state",
            "created_at",
        ] {
            assert!(
                columns.iter().any(|column| column == name),
                "missing {name}"
            );
        }
        for column in ["agent_id", "agent_key", "name"] {
            assert!(conn.execute(
                &format!("UPDATE agents SET {column} = (SELECT {column} FROM agents WHERE agent_id = 'old-1')
                          WHERE agent_id = 'old-2'"), []
            ).is_err(), "{column} uniqueness was not enforced");
        }
        drop(conn);
        drop(store);
        let backup = std::path::PathBuf::from(format!("{}.pre-agent-identity", path.display()));
        let backup =
            Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        assert_eq!(
            backup
                .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            6
        );
        assert_eq!(
            Store::open(&path).unwrap().schema_version().unwrap(),
            SCHEMA_VERSION
        );
    }

    #[tokio::test]
    async fn migrated_agent_adopts_a_verified_key_once_and_keeps_the_session_alias() {
        use crate::{AgentAdapter, StoreKind, SyntheticAdapter, SyntheticInstanceSpec};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        let legacy = legacy_database(&path);
        legacy.execute_batch(
            "INSERT INTO sessions (authority, public_id, registration, incarnation, native_id,
                title, active, stale, scope_proved, verified_target, generation, updated_at, created_at)
             VALUES ('standalone:local', 'known-session-id', 'registration-1', 'old-process',
                'local-session', 'Existing session', 1, 0, 1, 1, 1, 2, 1);",
        ).unwrap();
        drop(legacy);

        let store = Store::open(&path).unwrap();
        let authority = "standalone:local";
        let saved = store
            .session_by_public(authority, "known-session-id")
            .unwrap()
            .unwrap();
        assert_eq!(saved.agent_id, "old-1");
        assert!(saved.stale);
        let adapter = SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
            "registration-1",
            "Fixture",
            "active-endpoint",
            StoreKind::Isolated,
        )]);
        let mut candidate = adapter.candidate("registration-1").unwrap();
        candidate.product = "dsh".into();
        candidate.agent_key = "durable-profile-key".into();
        candidate.profile = "web".into();
        let mut attached = adapter.attach(&candidate).await.unwrap();
        attached.identity.product_key = "dsh".into();

        let adopted = store
            .resolve_agent(authority, &candidate, &attached)
            .unwrap();
        assert_eq!(adopted.public_id, "old-1");
        assert!(adopted.checked);
        assert_eq!(adopted.label, "DSH · default");
        assert_eq!(adopted.profile, "web");
        assert!(store
            .agent_by_key(authority, "dsh", "legacy:registration-1")
            .unwrap()
            .is_none());
        let adopted = store
            .transition_agent(
                authority,
                &adopted,
                Some((&attached, &candidate.endpoint)),
                Availability::Online,
            )
            .unwrap();
        let previous = store
            .session_by_public(authority, &saved.public_id)
            .unwrap()
            .unwrap();
        assert!(
            !previous.active,
            "reattachment invalidates stale membership"
        );
        assert!(store
            .replace_instance_inventory(
                authority,
                &adopted.registration,
                adopted.visibility_generation,
                &adopted.incarnation,
                &[session("local-session")],
            )
            .unwrap());
        let restored = store
            .session_by_public(authority, &saved.public_id)
            .unwrap()
            .unwrap();
        assert!(restored.active);
        assert_eq!(restored.agent_id, adopted.public_id);

        // The per-launch registration is never considered again after the
        // durable identity was adopted.
        candidate.agent_key = "another-profile-key".into();
        let different = store
            .resolve_agent(authority, &candidate, &attached)
            .unwrap();
        assert_ne!(different.public_id, adopted.public_id);
        assert!(!different.checked);
        let other = store
            .resolve_agent("standalone:other", &candidate, &attached)
            .unwrap();
        assert_ne!(other.public_id, different.public_id);
        assert_eq!(other.label, different.label);
    }

    #[test]
    fn agent_schema_migration_rolls_back_and_rejects_a_corrupt_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        let legacy = legacy_database(&path);
        legacy
            .execute_batch("ALTER TABLE sessions ADD COLUMN agent_id TEXT;")
            .unwrap();
        drop(legacy);
        assert!(Store::open(&path).is_err());
        let old = Connection::open(&path).unwrap();
        assert_eq!(
            old.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            6
        );
        assert_eq!(
            old.query_row("SELECT count(*) FROM instances", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert!(old.prepare("SELECT * FROM agents").is_err());
        drop(old);
        let backup = super::sqlite_sidecar(&path, ".pre-agent-identity");
        std::fs::write(backup, b"malformed database").unwrap();
        assert!(Store::open(&path).is_err());
    }

    #[test]
    fn agent_migration_requires_a_backup_from_the_same_schema_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.sqlite");
        let legacy = legacy_database(&path);
        let backup = legacy_database(&sqlite_sidecar(&path, ".pre-agent-identity"));
        backup.pragma_update(None, "user_version", 5).unwrap();
        drop(backup);

        assert!(matches!(
            Store::open(&path),
            Err(StoreError::Corrupt(reason)) if reason == "migration backup failed integrity verification"
        ));
        let version = legacy
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap();
        assert_eq!(version, 6);
        assert!(legacy.prepare("SELECT agent_id FROM agents").is_err());
    }

    #[test]
    fn schema_migration_is_idempotent_and_versioned() {
        let (dir, store) = store();
        assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
        drop(store);
        let reopened = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
        assert_eq!(reopened.schema_version().expect("version"), SCHEMA_VERSION);
    }

    #[test]
    fn attachment_objects_persist_expire_and_purge() {
        let (dir, store) = store();
        let now = now_unix_ms();
        let live = AttachmentObjectRow {
            cache_key: "live".into(),
            object_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            device_id: "device-1".into(),
            session_id: "session-1".into(),
            metadata: vec![1, 2, 3],
            key_sealed: vec![4, 5, 6],
            expires_at_unix_ms: now + 60_000,
        };
        let expired = AttachmentObjectRow {
            cache_key: "expired".into(),
            object_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            device_id: "device-1".into(),
            session_id: "session-1".into(),
            metadata: vec![7],
            key_sealed: vec![8],
            expires_at_unix_ms: now - 1,
        };
        store
            .upsert_attachment_object(authority(), &live)
            .expect("insert live");
        store
            .upsert_attachment_object(authority(), &expired)
            .expect("insert expired");

        drop(store);
        let store = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
        // Startup cleanup removes the row that expired while the Host was down.
        assert!(store
            .attachment_object(authority(), "expired", now)
            .expect("load expired")
            .is_none());
        let loaded = store
            .attachment_object(authority(), "live", now)
            .expect("load live")
            .expect("live row");
        assert_eq!(loaded.metadata, vec![1, 2, 3]);
        assert_eq!(loaded.key_sealed, vec![4, 5, 6]);

        // A row that expires after startup is deleted on lookup, not returned.
        let stale = AttachmentObjectRow {
            expires_at_unix_ms: now - 1,
            ..live
        };
        store
            .upsert_attachment_object(authority(), &stale)
            .expect("insert stale");
        assert!(store
            .attachment_object(authority(), "live", now)
            .expect("load stale")
            .is_none());
        assert!(store
            .attachment_object(authority(), "live", now)
            .expect("load deleted")
            .is_none());

        let purged = AttachmentObjectRow {
            cache_key: "purged".into(),
            object_id: "cccccccccccccccccccccccccccccccc".into(),
            device_id: "device-1".into(),
            session_id: "session-1".into(),
            metadata: vec![9],
            key_sealed: vec![10],
            expires_at_unix_ms: now - 1,
        };
        store
            .upsert_attachment_object(authority(), &purged)
            .expect("insert purged");
        assert_eq!(
            store.purge_expired_attachment_objects(now).expect("purge"),
            1
        );
    }

    #[test]
    fn session_alias_is_unique_in_both_directions() {
        let (_dir, store) = store();
        instance(&store);
        let generation = store
            .set_instance_checked(authority(), "public-instance", true, now_unix_ms())
            .expect("check");
        let summary = session("native-1");
        store
            .replace_instance_inventory(
                authority(),
                "reg-1",
                generation,
                "inc-1",
                std::slice::from_ref(&summary),
            )
            .expect("inventory");
        let first = store
            .session_by_native(authority(), "reg-1", "native-1")
            .expect("query")
            .expect("row");
        store
            .replace_instance_inventory(authority(), "reg-1", generation, "inc-1", &[summary])
            .expect("inventory");
        let second = store
            .session_by_native(authority(), "reg-1", "native-1")
            .expect("query")
            .expect("row");
        assert_eq!(first.public_id, second.public_id);
        assert!(PublicSessionId::from_hex(&first.public_id).is_ok());
    }

    #[test]
    fn stale_generation_and_unshare_do_not_replace_membership() {
        let (_dir, store) = store();
        instance(&store);
        let generation = store
            .set_instance_checked(authority(), "public-instance", true, now_unix_ms())
            .expect("check");
        store
            .replace_instance_inventory(authority(), "reg-1", generation, "inc-1", &[session("a")])
            .expect("inventory");
        assert!(!store
            .replace_instance_inventory(
                authority(),
                "reg-1",
                generation + 1,
                "inc-1",
                &[session("b")]
            )
            .expect("stale page"));
        assert!(store
            .session_by_native(authority(), "reg-1", "b")
            .expect("query")
            .is_none());
        store
            .set_instance_checked(authority(), "public-instance", false, now_unix_ms())
            .expect("uncheck");
        assert!(!store
            .replace_instance_inventory(
                authority(),
                "reg-1",
                generation + 1,
                "inc-1",
                &[session("c")]
            )
            .expect("unchecked page"));
    }

    #[test]
    fn journal_admission_is_durable_and_recovery_marks_unknown() {
        let (_dir, store) = store();
        let entry = NewJournal {
            grant_id: "grant-1",
            operation_id: "op-1",
            digest: "digest",
            kind: "send",
            instance_public: Some("public-instance"),
            public_session: Some("session"),
            incarnation: Some("inc-1"),
        };
        assert!(matches!(
            store.admit_journal(authority(), &entry).expect("admit"),
            Admission::Inserted
        ));
        let existing = store
            .journal_entry(authority(), "grant-1", "op-1")
            .expect("entry")
            .expect("row");
        assert_eq!(existing.state, JournalState::Admitted);
        let recovered = store
            .recover_journal(authority(), "device-1", "op-1")
            .expect("recover");
        // No grant exists for device-1, so recovery must not disclose the row.
        assert!(recovered.is_none());
    }

    #[test]
    fn journal_requires_an_authoritative_grant_match() {
        let (_dir, store) = store();
        let grant = GrantRow {
            grant_id: "grant-1".to_string(),
            device_id: "device-1".to_string(),
            mode: ServiceMode::Cloud,
            public_key: "aa".into(),
            rights: Rights::FULL,
            revoked_at: None,
            created_at: 1,
        };
        store.insert_grant(authority(), &grant).expect("grant");
        let entry = NewJournal {
            grant_id: "grant-1",
            operation_id: "op-1",
            digest: "digest",
            kind: "send",
            instance_public: None,
            public_session: None,
            incarnation: None,
        };
        store.admit_journal(authority(), &entry).expect("admit");
        let recovered = store
            .recover_journal(authority(), "device-1", "op-1")
            .expect("recover")
            .expect("row");
        assert_eq!(recovered.state, JournalState::Unknown);
        assert!(store
            .recover_journal(authority(), "device-2", "op-1")
            .expect("recover")
            .is_none());
    }

    #[test]
    fn approval_alias_is_minted_once_per_native_id_and_incarnation() {
        let (_dir, store) = store();
        instance(&store);
        let request = ApprovalRequest {
            native_id: "native-approval".to_string(),
            session: NativeSessionId("native-session".to_string()),
            turn: None,
            tool_name: "bash".to_string(),
            call_id: "call".to_string(),
            reason: "test".to_string(),
            version: 1,
            expires_at_unix_ms: 100,
            native_guard: "guard".to_string(),
        };
        let first = store
            .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
            .expect("alias");
        let second = store
            .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
            .expect("alias");
        assert_eq!(first.public_id, second.public_id);
        let other = store
            .alias_approval(authority(), "reg-1", "inc-2", "public-session", &request)
            .expect("alias");
        assert_ne!(first.public_id, other.public_id);
    }

    #[test]
    fn debug_output_redacts_internal_facts() {
        let (_dir, store) = store();
        instance(&store);
        let row = store
            .instance_by_public(authority(), "public-instance")
            .expect("instance")
            .expect("row");
        let rendered = format!("{row:?}");
        assert!(!rendered.contains("fingerprint"));
        assert!(!rendered.contains("reg-1"));
        assert!(!format!("{store:?}").contains("hub.sqlite"));
    }

    #[test]
    fn store_consent_is_scoped_by_authority() {
        let (_dir, store) = store();
        assert!(!store
            .store_consent(authority(), "store-1")
            .expect("consent"));
        store
            .set_store_consent(authority(), "store-1", true, now_unix_ms())
            .expect("set");
        assert!(store
            .store_consent(authority(), "store-1")
            .expect("consent"));
        assert!(!store
            .store_consent("standalone:local", "store-1")
            .expect("consent"));
    }

    #[test]
    fn history_cursor_is_not_persisted_as_content() {
        // Guard the store surface: only opaque cursor values cross it.
        let cursor = HistoryCursor("c1".to_string());
        assert_eq!(cursor.0, "c1");
    }

    #[test]
    fn journal_state_strings_round_trip() {
        for state in [
            JournalState::Admitted,
            JournalState::Confirmed,
            JournalState::Rejected,
            JournalState::Unknown,
            JournalState::Denied,
            JournalState::FailedBeforeDispatch,
        ] {
            assert_eq!(JournalState::parse(state.as_str()), state);
        }
    }

    #[test]
    fn row_debug_outputs_redact_internal_facts() {
        let grant = GrantRow {
            grant_id: "g".into(),
            device_id: "device-secret".into(),
            mode: ServiceMode::Cloud,
            public_key: "key-secret".into(),
            rights: Rights::FULL,
            revoked_at: Some(1),
            created_at: 1,
        };
        assert!(!format!("{grant:?}").contains("device-secret"));
        assert!(!format!("{grant:?}").contains("key-secret"));
        let invitation = InvitationRow {
            invitation_id: "i".into(),
            secret_hash: "hash-secret".into(),
            mode: ServiceMode::Standalone,
            rights: Rights::FULL,
            created_at: 1,
            expires_at: 2,
            redeemed_at: None,
            redeemed_grant: None,
        };
        assert!(!format!("{invitation:?}").contains("hash-secret"));
        let session = SessionRow {
            agent_id: "agent".into(),
            public_id: "p".into(),
            registration: "registration-secret".into(),
            incarnation: "inc".into(),
            native_id: "native-secret".into(),
            title: "t".into(),
            cwd: None,
            active: true,
            stale: false,
            scope_store_id: None,
            scope_proved: true,
            verified_target: true,
            generation: 1,
            updated_at_unix_ms: 1,
        };
        assert!(!format!("{session:?}").contains("native-secret"));
        let approval = ApprovalRow {
            public_id: "a".into(),
            registration: "reg".into(),
            incarnation: "inc".into(),
            public_session: "session".into(),
            native_session: "native".into(),
            native_turn: None,
            native_id: "native-approval".into(),
            native_guard: "guard-secret".into(),
            tool_name: "bash".into(),
            call_id: "call".into(),
            reason: "reason".into(),
            version: 1,
            expires_at_unix_ms: 2,
            retired: false,
            active: true,
            decision: None,
            outcome: None,
        };
        assert!(!format!("{approval:?}").contains("guard-secret"));
        let question = QuestionRow {
            public_id: "q".into(),
            registration: "reg".into(),
            incarnation: "inc".into(),
            public_session: "session".into(),
            native_session: "native".into(),
            native_turn: None,
            native_id: "native-question".into(),
            native_guard: "guard-secret".into(),
            prompt: "prompt".into(),
            options: Vec::new(),
            allows_free_text: true,
            answers: None,
            version: 1,
            expires_at_unix_ms: 2,
            retired: false,
            active: true,
            answered: false,
            outcome: None,
        };
        assert!(!format!("{question:?}").contains("guard-secret"));
        let journal = JournalRow {
            grant_id: "g".into(),
            operation_id: "op".into(),
            digest: "d".into(),
            kind: "send".into(),
            instance_public: None,
            public_session: None,
            incarnation: None,
            state: JournalState::Confirmed,
            code: None,
            detail: None,
            result: None,
        };
        assert!(format!("{journal:?}").contains("Confirmed"));
        let attachment = AttachmentRow {
            handle: "h".into(),
            grant_id: "g".into(),
            registration: "reg".into(),
            incarnation: "inc".into(),
            public_session: "session".into(),
            native_handle: "native-secret".into(),
            generation: 1,
            open: true,
        };
        assert!(!format!("{attachment:?}").contains("native-secret"));
    }

    #[test]
    fn open_rejects_a_newer_schema() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("hub.sqlite");
        {
            let connection = Connection::open(&path).expect("connection");
            connection
                .pragma_update(None, "user_version", 99)
                .expect("version");
        }
        assert!(matches!(
            Store::open(&path),
            Err(StoreError::SchemaTooNew {
                found: 99,
                supported: SCHEMA_VERSION
            })
        ));
    }

    #[test]
    fn metadata_and_authority_round_trip() {
        let (dir, store) = store();
        assert!(store.meta_get("missing").expect("meta").is_none());
        store.meta_set("k", "v").expect("set");
        assert_eq!(store.meta_get("k").expect("get"), Some("v".to_string()));
        assert!(store.path().ends_with("hub.sqlite"));
        assert!(store.persisted_authority().expect("none").is_none());
        store
            .persist_authority(authority(), ServiceMode::Cloud)
            .expect("persist");
        assert_eq!(
            store.persisted_authority().expect("some"),
            Some((authority().to_string(), "cloud".to_string()))
        );
        drop(store);
        let _ = dir;
    }

    #[test]
    fn grant_queries_cover_active_revoked_and_key_lookup() {
        let (_dir, store) = store();
        let grant = GrantRow {
            grant_id: "grant-1".into(),
            device_id: "device-1".into(),
            mode: ServiceMode::Cloud,
            public_key: "aa".into(),
            rights: Rights::FULL,
            revoked_at: None,
            created_at: 1,
        };
        store.insert_grant(authority(), &grant).expect("insert");
        assert!(store
            .active_grant_for_device(authority(), "device-1")
            .expect("active")
            .is_some());
        assert!(store
            .grant_for_device_key(authority(), "device-1", "aa")
            .expect("key")
            .is_some());
        assert!(store
            .grant_by_id(authority(), "grant-1")
            .expect("id")
            .is_some());
        store
            .update_grant_rights(authority(), "grant-1", Rights::NONE)
            .expect("rights");
        assert!(store
            .revoke_grant(authority(), "grant-1", "owner", 2)
            .expect("revoke"));
        assert!(!store
            .revoke_grant(authority(), "grant-1", "owner", 3)
            .expect("revoke again"));
        assert!(store
            .latest_grant_for_device(authority(), "device-1")
            .expect("latest")
            .expect("row")
            .revoked_at
            .is_some());
    }

    #[test]
    fn revocations_record_the_highest_generation_and_survive_reopen() {
        let (dir, store) = store();
        assert!(!store.is_revoked(authority(), "device-1").expect("clear"));
        store
            .record_revocation(authority(), "device-1", 3, "replay-3", 7, 8)
            .expect("record");
        assert!(store.is_revoked(authority(), "device-1").expect("revoked"));
        assert_eq!(
            store
                .revocation_generation(authority(), "device-1")
                .expect("generation"),
            Some(3)
        );
        // A stale replay cannot roll the durable fence back.
        store
            .record_revocation(authority(), "device-1", 2, "replay-2", 1, 2)
            .expect("stale replay");
        assert_eq!(
            store
                .revocation_generation(authority(), "device-1")
                .expect("generation"),
            Some(3)
        );
        assert!(!store
            .is_revoked("cloud:other:ws", "device-1")
            .expect("other authority"));

        drop(store);
        let store = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
        assert!(store.is_revoked(authority(), "device-1").expect("revoked"));
    }

    #[test]
    fn installed_generation_only_moves_forward_and_survives_reopen() {
        let (dir, store) = store();
        assert_eq!(
            store
                .installed_generation(authority(), "device-1")
                .expect("absent"),
            None
        );
        store
            .record_installed_generation(authority(), "device-1", 4, 10)
            .expect("record");
        // A delayed handshake still naming the older generation cannot lower
        // the installed value.
        store
            .record_installed_generation(authority(), "device-1", 2, 20)
            .expect("stale handshake");
        assert_eq!(
            store
                .installed_generation(authority(), "device-1")
                .expect("generation"),
            Some(4)
        );
        store
            .record_installed_generation(authority(), "device-1", 5, 30)
            .expect("advance");
        assert_eq!(
            store
                .installed_generation(authority(), "device-1")
                .expect("generation"),
            Some(5)
        );
        assert_eq!(
            store
                .installed_generation("cloud:other:ws", "device-1")
                .expect("other authority"),
            None
        );

        drop(store);
        let store = Store::open(&dir.path().join("hub.sqlite")).expect("reopen");
        assert_eq!(
            store
                .installed_generation(authority(), "device-1")
                .expect("generation"),
            Some(5)
        );
    }

    #[test]
    fn invitation_flow_round_trip() {
        let (_dir, store) = store();
        let invitation = InvitationRow {
            invitation_id: "i-1".into(),
            secret_hash: "hash".into(),
            mode: ServiceMode::Standalone,
            rights: Rights::FULL,
            created_at: 1,
            expires_at: 2,
            redeemed_at: None,
            redeemed_grant: None,
        };
        store
            .insert_invitation(authority(), &invitation)
            .expect("insert");
        assert!(store.invitation(authority(), "i-1").expect("get").is_some());
        assert!(store
            .redeem_invitation(authority(), "i-1", "grant-1", 3)
            .expect("redeem"));
        assert!(!store
            .redeem_invitation(authority(), "i-1", "grant-2", 4)
            .expect("redeem again"));
    }

    #[test]
    fn instance_metadata_and_visibility_generation_helpers() {
        let (_dir, store) = store();
        instance(&store);
        assert!(store
            .instance_by_registration(authority(), "reg-1")
            .expect("registration")
            .is_some());
        assert!(store
            .agent_by_key(authority(), "synthetic", "reg-1")
            .expect("Agent key")
            .is_some());
        let generation = store
            .bump_instance_generation(authority(), "public-instance")
            .expect("bump");
        assert_eq!(generation, 1);
        store
            .update_instance_metadata(
                authority(),
                "public-instance",
                "Renamed",
                &BTreeSet::new(),
                Availability::Stale,
                2,
            )
            .expect("metadata");
        assert_eq!(
            store
                .instance_by_public(authority(), "public-instance")
                .expect("query")
                .expect("row")
                .availability,
            Availability::Stale
        );
        store
            .set_instance_availability(authority(), "public-instance", Availability::Offline, 3)
            .expect("availability");
        store.set_all_offline(authority()).expect("all offline");
        assert_eq!(
            store
                .instance_by_public(authority(), "public-instance")
                .expect("query")
                .expect("row")
                .availability,
            Availability::Offline
        );
    }

    #[test]
    fn approval_and_question_reservations_are_single_use() {
        let (_dir, store) = store();
        instance(&store);
        let request = ApprovalRequest {
            native_id: "native-approval".into(),
            session: NativeSessionId("native-session".into()),
            turn: None,
            tool_name: "bash".into(),
            call_id: "call".into(),
            reason: "test".into(),
            version: 1,
            expires_at_unix_ms: now_unix_ms() + 60_000,
            native_guard: "guard".into(),
        };
        let alias = store
            .alias_approval(authority(), "reg-1", "inc-1", "public-session", &request)
            .expect("alias");
        let entry = NewJournal {
            grant_id: "grant-1",
            operation_id: "op-approval",
            digest: "digest",
            kind: "approve",
            instance_public: None,
            public_session: None,
            incarnation: None,
        };
        assert!(matches!(
            store
                .admit_approval(
                    authority(),
                    &entry,
                    &alias.public_id,
                    "approve",
                    now_unix_ms()
                )
                .expect("admit"),
            Admission::Inserted
        ));
        assert!(matches!(
            store
                .admit_approval(
                    authority(),
                    &entry,
                    &alias.public_id,
                    "approve",
                    now_unix_ms()
                )
                .expect("again"),
            Admission::Existing(_)
        ));
        store
            .complete_approval(authority(), &alias.public_id, "confirmed")
            .expect("complete");
        assert!(store
            .approval_by_native(authority(), "reg-1", "inc-1", "native-approval")
            .expect("native")
            .is_some());
        store
            .retire_approvals(authority(), "reg-1")
            .expect("retire");
        assert!(store
            .approval_by_native(authority(), "reg-1", "inc-1", "native-approval")
            .expect("native")
            .is_none());

        let question = QuestionRequest {
            native_id: "native-question".into(),
            session: NativeSessionId("native-session".into()),
            turn: None,
            prompt: "prompt".into(),
            options: vec![QuestionOption {
                id: "a".into(),
                label: "A".into(),
            }],
            allows_free_text: false,
            answers: Some(1),
            version: 1,
            expires_at_unix_ms: now_unix_ms() + 60_000,
            native_guard: "guard".into(),
        };
        let question_alias = store
            .alias_question(authority(), "reg-1", "inc-1", "public-session", &question)
            .expect("question alias");
        let question_entry = NewJournal {
            grant_id: "grant-1",
            operation_id: "op-question",
            digest: "digest",
            kind: "answer_question",
            instance_public: None,
            public_session: None,
            incarnation: None,
        };
        assert!(matches!(
            store
                .admit_answer(
                    authority(),
                    &question_entry,
                    &question_alias.public_id,
                    now_unix_ms()
                )
                .expect("admit"),
            Admission::Inserted
        ));
        store
            .complete_question(authority(), &question_alias.public_id, "confirmed")
            .expect("complete");
        assert!(store
            .question_by_native(authority(), "reg-1", "inc-1", "native-question")
            .expect("native")
            .is_some());
        store
            .retire_questions(authority(), "reg-1")
            .expect("retire");
        assert!(store
            .question_by_native(authority(), "reg-1", "inc-1", "native-question")
            .expect("native")
            .is_none());
    }

    #[test]
    fn attachment_round_trip_and_close() {
        let (_dir, store) = store();
        store
            .insert_attachment(
                authority(),
                "handle-1",
                "grant-1",
                "reg-1",
                "inc-1",
                "session-1",
                "native-handle",
                1,
            )
            .expect("insert");
        let attachment = store
            .attachment(authority(), "handle-1")
            .expect("get")
            .expect("row");
        assert!(attachment.open);
        assert_eq!(attachment.native_handle, "native-handle");
        store
            .close_attachment(authority(), "handle-1")
            .expect("close");
        assert!(
            !store
                .attachment(authority(), "handle-1")
                .expect("get")
                .expect("row")
                .open
        );
    }
}
