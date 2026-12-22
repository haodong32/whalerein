//! SQLite cache.
//!
//! Only `sync` writes session/event/cursor rows. Only `commands` writes the
//! command projection. Only `drafts` writes draft rows, and it seals their text
//! before storage. Sensitive payload columns are encrypted with a random cache
//! key held by `SecretStore`; the key never enters the database.

mod conversation;
#[cfg(windows)]
mod windows;

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};

use crate::api::{HostInfo, OnlineStatus, PendingCommand, SessionSummary};
use crate::session::SessionKey;

pub(crate) use conversation::HistoryView;

pub const CACHE_NONCE_LEN: usize = 12;
pub const SCHEMA_VERSION: i64 = 5;
const SESSION_AGENTS_BACKFILLED_KEY: &str = "session_agents_backfilled";
const HISTORY_CACHE_BYTES: u64 = 128 * 1024 * 1024;
/// `(session_id, agent_id, sealed summary, updated_at_unix_ms)` for one row.
type SealedSession = (String, String, Vec<u8>, i64);
/// How long an unknown send keeps its idempotency record. It is deliberately
/// longer than one command request lifetime so a retry after reconnecting can
/// still recover instead of submitting duplicate user text.
#[cfg(test)]
const SEND_INTENT_TTL_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("cache database error")]
    Database,
    #[error("cache encryption failed")]
    Encryption,
    #[error("cache key is invalid")]
    InvalidKey,
    #[error("history cursor does not continue the applied view")]
    HistoryGap,
    #[error("cache content projection does not match the active projection")]
    ProjectionMismatch,
    #[error("conversation history exceeds the cache budget")]
    HistoryBudget,
    #[error("cache payload is corrupt")]
    Corrupt,
    #[error("cache database is missing")]
    Missing,
    #[error("cache database is temporarily busy")]
    Busy,
}

impl From<rusqlite::Error> for CacheError {
    fn from(_: rusqlite::Error) -> Self {
        CacheError::Database
    }
}

/// Why a cache was quarantined and rebuilt. Pairing identity is never part of
/// the cache, so both variants preserve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheRebuild {
    /// The cache key is missing, was replaced, or no longer decrypts payloads.
    KeyMismatch,
    /// The file is not a SQLite database at all (file-level corruption).
    CorruptFile,
}

impl CacheRebuild {
    pub fn reason(self) -> &'static str {
        match self {
            Self::KeyMismatch => "cache_key_invalid",
            Self::CorruptFile => "cache_file_corrupt",
        }
    }
}

/// A missing or empty file is a valid new cache; a non-SQLite header is not.
fn has_sqlite_header(path: &Path) -> Result<bool, CacheError> {
    use std::io::Read;
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(_) => return Err(CacheError::Database),
    };
    let mut header = [0u8; 16];
    let read = file.read(&mut header).map_err(|_| CacheError::Database)?;
    Ok(read == 0 || (read == header.len() && &header == b"SQLite format 3\0"))
}

pub(crate) struct CommandIntent<'a> {
    pub request_id: &'a str,
    pub command_id: &'a str,
    pub host_id: &'a str,
    pub device_id: &'a str,
    pub access_url: &'a str,
    pub host_fingerprint: &'a str,
    pub command_kind: &'a str,
    /// Session scope of the durable command: the parent for a fork, the
    /// answered session for a question answer, or empty when the command has
    /// no session scope. It is a recorded client-side fact, never derived from
    /// a later caller-supplied batch id.
    pub command_parent_session_id: &'a str,
}

/// Holds SQLite's transaction until revocation has removed the cache.
#[cfg(unix)]
pub(crate) struct LockedPendingSnapshot<'a> {
    pub pending: Vec<PendingCommand>,
    conn: std::sync::MutexGuard<'a, Connection>,
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn profile_entry_stat(directory: &std::fs::File, name: &str) -> std::io::Result<libc::stat> {
    use std::os::fd::AsRawFd;
    let name = std::ffi::CString::new(name)
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { stat.assume_init() })
}

#[cfg(unix)]
fn sqlite_has_moved(conn: &Connection) -> Result<bool, CacheError> {
    let mut moved = 0i32;
    let status = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            std::ptr::null(),
            rusqlite::ffi::SQLITE_FCNTL_HAS_MOVED,
            (&mut moved as *mut i32).cast(),
        )
    };
    if status != rusqlite::ffi::SQLITE_OK {
        return Err(CacheError::Database);
    }
    Ok(moved != 0)
}

#[cfg(unix)]
impl LockedPendingSnapshot<'_> {
    #[allow(clippy::unnecessary_cast)] // libc stat field widths differ by platform.
    pub(crate) fn matches_name(&self, directory: &std::fs::File) -> bool {
        match profile_entry_stat(directory, "cache.sqlite3") {
            Ok(actual) => {
                (actual.st_mode & libc::S_IFMT) == libc::S_IFREG
                    && actual.st_nlink == 1
                    && self.device == actual.st_dev as u64
                    && self.inode == actual.st_ino as u64
                    && matches!(sqlite_has_moved(&self.conn), Ok(false))
            }
            Err(_) => false,
        }
    }
    pub(crate) fn removed_from_profile(&self, directory: &std::fs::File) -> bool {
        matches!(profile_entry_stat(directory,"cache.sqlite3"),Err(error) if error.kind()==std::io::ErrorKind::NotFound)
            && matches!(sqlite_has_moved(&self.conn), Ok(true))
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheProvenance {
    profile_device: u64,
    profile_inode: u64,
    device: u64,
    inode: u64,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheProvenance {
    profile: windows::Identity,
    database: windows::Identity,
}

#[cfg(unix)]
impl Drop for LockedPendingSnapshot<'_> {
    fn drop(&mut self) {
        let _ = self.conn.execute_batch("ROLLBACK");
    }
}

pub struct Cache {
    conn: Mutex<Connection>,
    #[cfg(any(unix, windows))]
    provenance: Option<CacheProvenance>,
    #[cfg(any(unix, windows))]
    revocation_only: bool,
    key: zeroize::Zeroizing<[u8; 32]>,
    history_budget_bytes: u64,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cache(..)")
    }
}

impl Cache {
    #[cfg(all(test, unix))]
    pub(crate) fn sqlite_connection_identity(&self) -> usize {
        let conn = self.conn.lock().expect("cache lock");
        unsafe { conn.handle() as usize }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn has_revocation_provenance(&self) -> bool {
        self.provenance.is_some()
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn is_revocation_only(&self) -> bool {
        self.revocation_only
    }

    pub(crate) fn has_key(&self, key: &[u8]) -> bool {
        *self.key == key
    }

    /// Open the cache, rebuilding a cache that cannot be read with `key`.
    ///
    /// Only two cases are rebuilt automatically: a key that does not match the
    /// database (missing or tampered cache key) and a file whose header is not
    /// SQLite (file-level corruption). A busy or future-schema database is
    /// returned as an error instead of being destroyed. Pairing lives in the
    /// configuration and SecretStore, so rebuilding never changes identity.
    pub fn open_recovering(
        path: &Path,
        key: [u8; 32],
    ) -> Result<(Self, Option<CacheRebuild>), CacheError> {
        if !has_sqlite_header(path)? {
            Self::quarantine(path)?;
            return Ok((Self::open(path, key)?, Some(CacheRebuild::CorruptFile)));
        }
        match Self::open(path, key) {
            Ok(cache) => Ok((cache, None)),
            Err(CacheError::InvalidKey) => {
                Self::quarantine(path)?;
                Ok((Self::open(path, key)?, Some(CacheRebuild::KeyMismatch)))
            }
            Err(error) => Err(error),
        }
    }

    /// Move a corrupt or undecryptable cache aside so a fresh one can be
    /// created without touching pairing configuration or credentials.
    fn quarantine(path: &Path) -> Result<(), CacheError> {
        let target = path.with_file_name("cache.sqlite3.quarantine");
        let mut moved = false;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let source = PathBuf::from(format!("{}{suffix}", path.display()));
            let destination = PathBuf::from(format!("{}{suffix}", target.display()));
            if destination
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_file())
            {
                std::fs::remove_file(&destination).map_err(|_| CacheError::Database)?;
            }
            match std::fs::rename(&source, &destination) {
                Ok(()) => moved = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(CacheError::Database),
            }
        }
        if moved {
            Ok(())
        } else {
            Err(CacheError::Missing)
        }
    }

    pub fn open(path: &Path, key: [u8; 32]) -> Result<Self, CacheError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| CacheError::Database)?;
        }
        let conn = Connection::open(path)?;
        // A revoked profile may have been replaced after this connection was
        // opened. Closing it must not checkpoint a potentially foreign WAL.
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        #[allow(unused_mut)] // Unix records provenance after initialization.
        let mut cache = Self {
            conn: Mutex::new(conn),
            #[cfg(any(unix, windows))]
            provenance: None,
            #[cfg(any(unix, windows))]
            revocation_only: false,
            key: zeroize::Zeroizing::new(key),
            history_budget_bytes: HISTORY_CACHE_BYTES,
        };
        cache.initialize_schema()?;
        cache.verify_key()?;
        cache.backfill_session_agents()?;
        #[cfg(any(unix, windows))]
        {
            cache.provenance = cache.capture_provenance(path);
        }
        Ok(cache)
    }

    pub fn open_in_memory(key: [u8; 32]) -> Result<Self, CacheError> {
        let cache = Self {
            conn: Mutex::new(Connection::open_in_memory()?),
            #[cfg(any(unix, windows))]
            provenance: None,
            #[cfg(any(unix, windows))]
            revocation_only: false,
            key: zeroize::Zeroizing::new(key),
            history_budget_bytes: HISTORY_CACHE_BYTES,
        };
        cache.initialize_schema()?;
        cache.verify_key()?;
        cache.backfill_session_agents()?;
        Ok(cache)
    }

    /// Prove that this database belongs to `self.key`.
    ///
    /// New databases store a public tag derived from the random key. A legacy
    /// database without the tag is verified by decrypting one existing sealed
    /// payload; a failure means the cache key was lost or replaced and the
    /// payloads are unreadable.
    fn verify_key(&self) -> Result<(), CacheError> {
        let tag = hex::encode(&crate::util::sha256(self.key.as_slice())[..16]);
        let conn = self.conn.lock().expect("cache mutex");
        let stored: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key='cache_key_tag'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(stored) = stored {
            return if stored == tag {
                Ok(())
            } else {
                Err(CacheError::InvalidKey)
            };
        }
        let probe: Option<(String, String, Vec<u8>)> = conn
            .query_row(
                "SELECT host_id,session_id,summary FROM sessions LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((host_id, session_id, blob)) = probe {
            let key = SessionKey {
                host_id,
                session_id,
            };
            self.open_blob(&session_aad(&key), &blob)
                .map_err(|_| CacheError::InvalidKey)?;
        } else {
            let probe: Option<(String, String, String, Vec<u8>)> = conn
                .query_row(
                    "SELECT host_id,session_id,message_id,payload FROM conversation_messages LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            if let Some((host, session, message_id, blob)) = probe {
                let key = SessionKey {
                    host_id: host,
                    session_id: session,
                };
                self.open_blob(&conversation::aad(&key, &message_id), &blob)
                    .map_err(|_| CacheError::InvalidKey)?;
            }
        }
        conn.execute(
            "INSERT INTO meta(key,value) VALUES('cache_key_tag',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![tag],
        )?;
        Ok(())
    }

    /// Fill the readable `agent_id` projection for session rows written before
    /// schema 5, exactly once.
    ///
    /// Summaries remain sealed; only rows whose mapping is not yet materialized
    /// are decrypted, and rows whose summary has no Agent or cannot be read
    /// stay unmapped. A `session_agents_backfilled` marker written in the same
    /// transaction as the mappings makes this crash-safe and prevents corrupt
    /// or intentionally empty rows from being retried on every open. Runs after
    /// key verification so an unreadable legacy cache is rejected before any
    /// payload is touched.
    fn backfill_session_agents(&self) -> Result<(), CacheError> {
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

    fn initialize_schema(&self) -> Result<(), CacheError> {
        {
            let conn = self.conn.lock().expect("cache mutex");
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            conn.execute_batch(
                "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; BEGIN IMMEDIATE;",
            )?;
        }
        // One SQLite write transaction covers both schema inspection and ALTERs.
        // Separate Core instances must not race after observing the same missing column.
        let result = self
            .initialize()
            .and_then(|_| self.initialize_conversations())
            .and_then(|_| self.trim_history_cache(None));
        let conn = self.conn.lock().expect("cache mutex");
        if result.is_ok() {
            conn.execute_batch("COMMIT")?;
        } else {
            let _ = conn.execute_batch("ROLLBACK");
        }
        result
    }

    fn initialize(&self) -> Result<(), CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY,value TEXT NOT NULL)",
        )?;
        let previous: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key='schema_version'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(version) = previous.as_deref() {
            match version {
                "1" => conn
                    .execute_batch("DROP TABLE IF EXISTS events; DROP TABLE IF EXISTS sessions;")?,
                // Schema 4 adds `archived` to the sealed Session summary. Cached
                // summaries from schema 2 and 3 cannot represent it, so they are
                // discarded instead of surfacing as an unarchived Session.
                "2" | "3" => conn.execute_batch("DROP TABLE IF EXISTS sessions;")?,
                // Schema 5 adds the readable `sessions.agent_id` mapping. Rows
                // from schema 4 stay intact and are backfilled after the cache
                // key is verified, so their sealed summaries are decrypted only
                // once the database is proven to belong to this key.
                "4" | "5" => {}
                _ => return Err(CacheError::Corrupt),
            }
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS hosts (
                 host_id TEXT PRIMARY KEY,
                 protocol_version INTEGER NOT NULL,
                 fingerprint TEXT NOT NULL,
                 updated_at_unix_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sessions (
                 host_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 summary BLOB NOT NULL,
                 complete INTEGER NOT NULL,
                 source TEXT NOT NULL,
                 updated_at_unix_ms INTEGER NOT NULL,
                 seen_updated_at_unix_ms INTEGER NOT NULL DEFAULT 0,
                 agent_id TEXT NOT NULL DEFAULT '',
                 PRIMARY KEY(host_id,session_id)
             );
             CREATE TABLE IF NOT EXISTS commands (
                 request_id TEXT PRIMARY KEY,
                 command_id TEXT NOT NULL,
                 status TEXT NOT NULL,
                 error_code TEXT,
                 updated_at_unix_ms INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS drafts (
                 host_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 sealed_text BLOB NOT NULL,
                 updated_at_unix_ms INTEGER NOT NULL,
                 PRIMARY KEY(host_id,session_id)
             );
             CREATE TABLE IF NOT EXISTS model_catalogs (
                 host_id TEXT NOT NULL,
                 agent_id TEXT NOT NULL,
                 catalog BLOB NOT NULL,
                 updated_at_unix_ms INTEGER NOT NULL,
                 PRIMARY KEY(host_id,agent_id)
             );",
        )?;
        #[cfg(test)]
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS send_intents (
                 host_id TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 digest TEXT NOT NULL,
                 request_id TEXT NOT NULL,
                 command_id TEXT NOT NULL,
                 created_at_unix_ms INTEGER NOT NULL,
                 PRIMARY KEY(host_id,session_id,digest)
             );",
        )?;
        // The drafts table is additive: an existing version-2 database gains it
        // in the same migration transaction without a version bump, and older
        // binaries safely ignore the extra table.
        // Add recovery routing without rebuilding the durable command journal.
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(commands)")?
            .query_map([], |row| row.get(1))?
            .collect::<Result<_, _>>()?;
        for column in [
            "host_id",
            "device_id",
            "access_url",
            "host_fingerprint",
            "command_kind",
            "command_parent_session_id",
        ] {
            if !columns.iter().any(|name| name == column) {
                conn.execute_batch(&format!(
                    "ALTER TABLE commands ADD COLUMN {column} TEXT NOT NULL DEFAULT '';"
                ))?;
            }
        }
        let session_columns: Vec<String> = conn
            .prepare("PRAGMA table_info(sessions)")?
            .query_map([], |row| row.get(1))?
            .collect::<Result<_, _>>()?;
        if !session_columns
            .iter()
            .any(|name| name == "seen_updated_at_unix_ms")
        {
            conn.execute_batch(
                "ALTER TABLE sessions ADD COLUMN seen_updated_at_unix_ms INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if !session_columns.iter().any(|name| name == "agent_id") {
            conn.execute_batch(
                "ALTER TABLE sessions ADD COLUMN agent_id TEXT NOT NULL DEFAULT '';",
            )?;
        }
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SCHEMA_VERSION.to_string()],
        )?;
        Ok(())
    }

    fn seal(&self, aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, CacheError> {
        let (nonce, ciphertext) = whalerein_crypto::seal_local(&self.key, aad, plaintext)
            .map_err(|_| CacheError::Encryption)?;
        let mut sealed = Vec::with_capacity(CACHE_NONCE_LEN + ciphertext.len());
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(&ciphertext);
        Ok(sealed)
    }

    fn open_blob(&self, aad: &[u8], blob: &[u8]) -> Result<Vec<u8>, CacheError> {
        if blob.len() <= CACHE_NONCE_LEN {
            return Err(CacheError::Corrupt);
        }
        let (nonce, ciphertext) = blob.split_at(CACHE_NONCE_LEN);
        whalerein_crypto::open_local(&self.key, aad, nonce, ciphertext)
            .map_err(|_| CacheError::Corrupt)
    }

    pub fn put_hosts(&self, hosts: &[HostInfo]) -> Result<(), CacheError> {
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM hosts", [])?;
        for host in hosts {
            // `online` is connection state and lives only in runtime memory.
            tx.execute(
                "INSERT INTO hosts(host_id, protocol_version, fingerprint, updated_at_unix_ms)
                 VALUES(?1, ?2, ?3, ?4)",
                params![
                    host.host_id,
                    host.protocol_version,
                    host.fingerprint,
                    crate::util::now_unix_ms()
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Last known Host directory. `online` is never cached: callers must not
    /// present a cached row as connected.
    pub fn load_hosts(&self) -> Result<Vec<HostInfo>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        let mut statement = conn
            .prepare("SELECT host_id, protocol_version, fingerprint FROM hosts ORDER BY host_id")?;
        let rows = statement.query_map([], |row| {
            Ok(HostInfo {
                host_id: row.get(0)?,
                // Online is deliberately not cached; callers must ask Access.
                online: false,
                protocol_version: row.get(1)?,
                fingerprint: row.get(2)?,
                ..Default::default()
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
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
        // A partial upsert preserves a known mapping when the incoming summary
        // omits the Agent. Hydrate the sealed summary from that mapping in the
        // same transaction so readers never see a summary that contradicts it.
        let mut normalized = Vec::with_capacity(sessions.len());
        for session in sessions {
            let mut session = session.clone();
            if session.instance_id.is_empty() {
                let existing: Option<(String, Vec<u8>)> = tx
                    .query_row(
                        "SELECT agent_id, summary FROM sessions WHERE host_id=?1 AND session_id=?2",
                        params![host_id, session.session_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let mut known_agent = existing
                    .as_ref()
                    .map(|(agent_id, _)| agent_id.clone())
                    .filter(|agent_id| !agent_id.is_empty());
                if known_agent.is_none() {
                    // An out-of-band row may still carry its Agent only in the
                    // sealed summary (empty mapping column); recover it so a
                    // partial refresh cannot erase the last known mapping.
                    if let Some((_, blob)) = &existing {
                        let key = SessionKey {
                            host_id: host_id.to_owned(),
                            session_id: session.session_id.clone(),
                        };
                        if let Ok(bytes) = self.open_blob(&session_aad(&key), blob) {
                            if let Ok(previous) = serde_json::from_slice::<SessionSummary>(&bytes) {
                                if !previous.instance_id.is_empty() {
                                    known_agent = Some(previous.instance_id);
                                }
                            }
                        }
                    }
                }
                if let Some(agent_id) = known_agent {
                    session.instance_id = agent_id;
                }
            }
            normalized.push(session);
        }
        let sealed = self.sealed_sessions(host_id, &normalized)?;
        let now = crate::util::now_unix_ms();
        for (id, agent_id, body, session_updated_at) in sealed {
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
                    session_updated_at,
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
        let now = crate::util::now_unix_ms();
        for (id, agent_id, body, session_updated_at) in sealed {
            let seen_at = previous_seen
                .get(&id)
                .copied()
                .filter(|seen| *seen > 0)
                .unwrap_or(session_updated_at);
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

    /// Read the persisted Agent owning one cached session.
    ///
    /// The mapping is an independent column on the session row, so the normal
    /// path resolves cold-start/deep-link sessions without decrypting their
    /// sealed summary. If a row exists with an empty mapping (for example one
    /// inserted after the one-time backfill marker), decrypt its summary once,
    /// fill `agent_id` when it names an Agent, and return it; corrupt or
    /// Agent-less rows safely return `None`.
    pub fn cached_session_agent(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> Result<Option<String>, CacheError> {
        if host_id.is_empty() || session_id.is_empty() {
            return Ok(None);
        }
        let agent_id: Option<String> = self
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(agent_id) = agent_id else {
            return Ok(None);
        };
        if !agent_id.is_empty() {
            return Ok(Some(agent_id));
        }
        // Lazy repair for out-of-band rows written after the one-time backfill:
        // re-read the row and fill the mapping inside one Immediate transaction,
        // so a concurrent mapping write/delete cannot interleave between the
        // read that found it empty and the conditional update. Corrupt or
        // Agent-less rows safely return None.
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let stored: Option<(String, Vec<u8>)> = tx
            .query_row(
                "SELECT agent_id, summary FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((agent_id, blob)) = stored else {
            return Ok(None);
        };
        if !agent_id.is_empty() {
            return Ok(Some(agent_id));
        }
        let key = SessionKey {
            host_id: host_id.to_owned(),
            session_id: session_id.to_owned(),
        };
        let Ok(bytes) = self.open_blob(&session_aad(&key), &blob) else {
            return Ok(None);
        };
        let Ok(session) = serde_json::from_slice::<SessionSummary>(&bytes) else {
            return Ok(None);
        };
        if session.instance_id.is_empty() {
            return Ok(None);
        }
        tx.execute(
            "UPDATE sessions SET agent_id=?1
                  WHERE host_id=?2 AND session_id=?3 AND agent_id=''",
            params![session.instance_id.as_str(), host_id, session_id],
        )?;
        tx.commit()?;
        Ok(Some(session.instance_id))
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
        for row in rows {
            let (id, body, agent_id) = row?;
            let key = SessionKey {
                host_id: host_id.into(),
                session_id: id,
            };
            let bytes = self.open_blob(&session_aad(&key), &body)?;
            let mut session: SessionSummary =
                serde_json::from_slice(&bytes).map_err(|_| CacheError::Corrupt)?;
            // The mapping column is authoritative when present; a legacy or
            // partially written summary may disagree with it.
            if !agent_id.is_empty() {
                session.instance_id = agent_id;
            }
            sessions.push(session);
        }
        sort_sessions(&mut sessions);
        Ok(sessions)
    }
    pub fn get_session(&self, key: &SessionKey) -> Result<Option<SessionSummary>, CacheError> {
        let stored: Option<(Vec<u8>, String)> = self
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT summary, agent_id FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![key.host_id, key.session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        stored
            .map(|(blob, agent_id)| {
                let bytes = self.open_blob(&session_aad(key), &blob)?;
                let mut session: SessionSummary =
                    serde_json::from_slice(&bytes).map_err(|_| CacheError::Corrupt)?;
                if !agent_id.is_empty() {
                    session.instance_id = agent_id;
                }
                Ok(session)
            })
            .transpose()
    }

    #[cfg(test)]
    pub(crate) fn record_command_intent(
        &self,
        request_id: &str,
        command_id: &str,
        host_id: &str,
        device_id: &str,
        access_url: &str,
        host_fingerprint: &str,
    ) -> Result<(), CacheError> {
        self.record_typed_command_intent(CommandIntent {
            request_id,
            command_id,
            host_id,
            device_id,
            access_url,
            host_fingerprint,
            command_kind: "",
            command_parent_session_id: "",
        })
    }

    pub(crate) fn record_typed_command_intent(
        &self,
        intent: CommandIntent<'_>,
    ) -> Result<(), CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        conn.execute("INSERT INTO commands(request_id, command_id, host_id, device_id, access_url, host_fingerprint, command_kind, command_parent_session_id, status, updated_at_unix_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'unknown', ?9)", params![intent.request_id, intent.command_id, intent.host_id, intent.device_id, intent.access_url, intent.host_fingerprint, intent.command_kind, intent.command_parent_session_id, crate::util::now_unix_ms()])?;
        Ok(())
    }

    /// Recorded command kind and session scope for one request identity.
    pub(crate) fn command_identity(
        &self,
        request_id: &str,
    ) -> Result<Option<(String, String)>, CacheError> {
        self.conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT command_kind, command_parent_session_id FROM commands WHERE request_id=?1",
                [request_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    /// Recorded request identity for a durable command id, preferring a
    /// non-terminal row so recovery by command id settles the pending identity.
    pub(crate) fn request_id_for_command(
        &self,
        command_id: &str,
    ) -> Result<Option<String>, CacheError> {
        self.conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT request_id FROM commands WHERE command_id=?1 ORDER BY CASE WHEN status IN ('unknown', 'received', 'host_accepted') THEN 0 ELSE 1 END, updated_at_unix_ms DESC, request_id LIMIT 1",
                [command_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn remove_unsent_command(&self, request_id: &str) -> Result<(), CacheError> {
        self.conn.lock().expect("cache mutex").execute(
            "DELETE FROM commands WHERE request_id=?1 AND status='unknown'",
            [request_id],
        )?;
        Ok(())
    }

    pub(crate) fn pending_commands(&self) -> Result<Vec<PendingCommand>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        Self::read_pending_commands(&conn)
    }

    fn read_pending_commands(conn: &Connection) -> Result<Vec<PendingCommand>, CacheError> {
        let mut statement = conn.prepare("SELECT request_id, command_id, host_id, device_id, status, access_url, host_fingerprint FROM commands WHERE status IN ('unknown', 'received', 'host_accepted') ORDER BY updated_at_unix_ms, request_id")?;
        let rows = statement
            .query_map([], |row| {
                let status: String = row.get(4)?;
                Ok(PendingCommand {
                    access_url: row.get(5)?,
                    host_fingerprint: row.get(6)?,
                    request_id: row.get(0)?,
                    command_id: row.get(1)?,
                    host_id: row.get(2)?,
                    device_id: row.get(3)?,
                    status: match status.as_str() {
                        "received" => OnlineStatus::Received,
                        "host_accepted" => OnlineStatus::HostAccepted,
                        _ => OnlineStatus::Unknown,
                    },
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)]
    fn capture_provenance(&self, path: &Path) -> Option<CacheProvenance> {
        use std::os::unix::fs::MetadataExt;
        let parent = std::fs::symlink_metadata(path.parent()?).ok()?;
        let db = std::fs::symlink_metadata(path).ok()?;
        if !parent.is_dir()
            || parent.mode() & 0o022 != 0
            || parent.uid() != unsafe { libc::geteuid() }
            || !db.is_file()
            || db.nlink() != 1
        {
            return None;
        }
        let conn = self.conn.try_lock().ok()?;
        if !matches!(sqlite_has_moved(&conn), Ok(false)) {
            return None;
        }
        Some(CacheProvenance {
            profile_device: parent.dev(),
            profile_inode: parent.ino(),
            device: db.dev(),
            inode: db.ino(),
        })
    }

    #[cfg(windows)]
    fn capture_provenance(&self, path: &Path) -> Option<CacheProvenance> {
        let conn = self.conn.try_lock().ok()?;
        windows::prove(&conn, path.parent()?).ok()
    }

    #[cfg(windows)]
    pub(crate) fn open_existing_verified(
        path: &Path,
        key: [u8; 32],
        directory: &std::fs::File,
    ) -> Result<Self, CacheError> {
        let conn = Connection::open_with_flags(
            windows::directory_path(directory)?.join("cache.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        let provenance = windows::prove(&conn, path.parent().ok_or(CacheError::Corrupt)?)?;
        if provenance.profile != windows::directory_identity(directory)? {
            return Err(CacheError::Corrupt);
        }
        Ok(Self {
            conn: Mutex::new(conn),
            provenance: Some(provenance),
            revocation_only: true,
            key: zeroize::Zeroizing::new(key),
            history_budget_bytes: HISTORY_CACHE_BYTES,
        })
    }

    #[cfg(windows)]
    pub(crate) fn pending_commands_verified(
        &self,
        directory: &std::fs::File,
        profile: &Path,
    ) -> Result<Vec<PendingCommand>, CacheError> {
        let provenance = self.provenance.ok_or(CacheError::Corrupt)?;
        let conn = self.conn.lock().map_err(|_| CacheError::Database)?;
        if windows::prove(&conn, profile)? != provenance
            || windows::directory_identity(directory)? != provenance.profile
        {
            return Err(CacheError::Corrupt);
        }
        windows::no_sidecars(directory)?;
        let transaction =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    CacheError::Busy
                }
                _ => CacheError::Database,
            })?;
        let mode: String = transaction.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(CacheError::Corrupt);
        }
        let pending = Self::read_pending_commands(&transaction)?;
        windows::no_sidecars(directory)?;
        if windows::prove(&conn, profile)? != provenance {
            return Err(CacheError::Corrupt);
        }
        Ok(pending)
    }

    #[cfg(windows)]
    pub(crate) fn matches_profile(&self, directory: &std::fs::File, profile: &Path) -> bool {
        let Some(provenance) = self.provenance else {
            return false;
        };
        let Ok(conn) = self.conn.try_lock() else {
            return false;
        };
        matches!(windows::prove(&conn, profile), Ok(actual) if actual == provenance)
            && matches!(windows::directory_identity(directory), Ok(id) if id == provenance.profile)
    }

    /// Release the file handle without discarding the durable pending journal.
    #[cfg(windows)]
    pub(crate) fn release_for_revocation(&self) -> Result<(), CacheError> {
        let replacement = Self::open_in_memory(*self.key)?
            .conn
            .into_inner()
            .map_err(|_| CacheError::Database)?;
        *self.conn.lock().map_err(|_| CacheError::Database)? = replacement;
        Ok(())
    }

    /// Initialize a Cache around an already existing database without creating
    /// or migrating it; business rows are not read until provenance is checked.
    #[cfg(unix)]
    pub(crate) fn open_existing_verified(
        path: &Path,
        key: [u8; 32],
        directory: &std::fs::File,
    ) -> Result<Self, CacheError> {
        use std::os::unix::fs::MetadataExt;
        let parent = std::fs::symlink_metadata(path.parent().ok_or(CacheError::Database)?)
            .map_err(|_| CacheError::Database)?;
        let held = directory.metadata().map_err(|_| CacheError::Database)?;
        if !parent.is_dir()
            || parent.mode() & 0o022 != 0
            || parent.uid() != unsafe { libc::geteuid() }
            || parent.dev() != held.dev()
            || parent.ino() != held.ino()
        {
            return Err(CacheError::Corrupt);
        }
        let initial = profile_entry_stat(directory, "cache.sqlite3").map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                CacheError::Missing
            } else {
                CacheError::Database
            }
        })?;
        if (initial.st_mode & libc::S_IFMT) != libc::S_IFREG || initial.st_nlink != 1 {
            return Err(CacheError::Corrupt);
        }
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        let mut cache = Self {
            conn: Mutex::new(conn),
            provenance: None,
            revocation_only: true,
            key: zeroize::Zeroizing::new(key),
            history_budget_bytes: HISTORY_CACHE_BYTES,
        };
        let provenance = cache.capture_provenance(path).ok_or(CacheError::Corrupt)?;
        #[allow(clippy::unnecessary_cast)]
        if provenance.profile_device != held.dev()
            || provenance.profile_inode != held.ino()
            || provenance.device != initial.st_dev as u64
            || provenance.inode != initial.st_ino as u64
        {
            return Err(CacheError::Corrupt);
        }
        cache.provenance = Some(provenance);
        Ok(cache)
    }

    /// Snapshot through this Cache's existing SQLite connection. The caller
    /// holds the profile guard and keeps this transaction until cleanup ends.
    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)]
    pub(crate) fn pending_commands_from_existing<'a>(
        &'a self,
        directory: &std::fs::File,
        profile: &Path,
    ) -> Result<LockedPendingSnapshot<'a>, CacheError> {
        use std::os::unix::fs::MetadataExt;
        fn no_sidecars(directory: &std::fs::File) -> Result<(), CacheError> {
            for name in [
                "cache.sqlite3-journal",
                "cache.sqlite3-wal",
                "cache.sqlite3-shm",
            ] {
                match profile_entry_stat(directory, name) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Ok(_) if name == "cache.sqlite3-journal" => return Err(CacheError::Busy),
                    _ => return Err(CacheError::Corrupt),
                }
            }
            Ok(())
        }
        let provenance = self.provenance.ok_or(CacheError::Corrupt)?;
        let held = directory.metadata().map_err(|_| CacheError::Database)?;
        let current = std::fs::symlink_metadata(profile).map_err(|_| CacheError::Database)?;
        if !current.is_dir()
            || current.mode() & 0o022 != 0
            || current.uid() != unsafe { libc::geteuid() }
            || held.dev() != provenance.profile_device
            || held.ino() != provenance.profile_inode
            || current.dev() != provenance.profile_device
            || current.ino() != provenance.profile_inode
        {
            return Err(CacheError::Corrupt);
        }
        no_sidecars(directory)?;
        let conn = self.conn.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => CacheError::Busy,
            std::sync::TryLockError::Poisoned(_) => CacheError::Database,
        })?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| match error.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    CacheError::Busy
                }
                _ => CacheError::Database,
            })?;
        let mut snapshot = LockedPendingSnapshot {
            pending: Vec::new(),
            conn,
            device: provenance.device,
            inode: provenance.inode,
        };
        if !snapshot.matches_name(directory) {
            return Err(CacheError::Corrupt);
        }
        no_sidecars(directory)?;
        let mode: String = snapshot
            .conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(CacheError::Corrupt);
        }
        snapshot.pending = Self::read_pending_commands(&snapshot.conn)?;
        no_sidecars(directory)?;
        let current = std::fs::symlink_metadata(profile).map_err(|_| CacheError::Database)?;
        if current.dev() != provenance.profile_device
            || current.ino() != provenance.profile_inode
            || !snapshot.matches_name(directory)
        {
            return Err(CacheError::Corrupt);
        }
        Ok(snapshot)
    }

    pub fn put_command(
        &self,
        request_id: &str,
        command_id: &str,
        status: OnlineStatus,
        error_code: Option<&str>,
    ) -> Result<(), CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        conn.execute(
            "INSERT INTO commands(request_id, command_id, status, error_code, updated_at_unix_ms)
             VALUES(?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(request_id) DO UPDATE SET
                 status = excluded.status,
                 error_code = excluded.error_code,
                 updated_at_unix_ms = excluded.updated_at_unix_ms",
            params![
                request_id,
                command_id,
                status.as_str(),
                error_code,
                crate::util::now_unix_ms()
            ],
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn get_command(
        &self,
        request_id: &str,
    ) -> Result<Option<(String, String, Option<String>)>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        conn.query_row(
            "SELECT command_id, status, error_code FROM commands WHERE request_id = ?1",
            params![request_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(Into::into)
    }

    /// Non-terminal and unknown command counts used by doctor.
    pub fn command_counts(&self) -> Result<(u64, u64), CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        let non_terminal: i64 = conn.query_row(
            "SELECT COUNT(*) FROM commands WHERE status IN ('received', 'host_accepted')",
            [],
            |row| row.get(0),
        )?;
        let unknown: i64 = conn.query_row(
            "SELECT COUNT(*) FROM commands WHERE status = 'unknown'",
            [],
            |row| row.get(0),
        )?;
        Ok((non_terminal as u64, unknown as u64))
    }

    /// Draft text is sealed by `drafts` before it reaches this storage layer;
    /// the cache only stores the opaque nonce/ciphertext blob.
    pub(crate) fn put_draft(
        &self,
        host_id: &str,
        session_id: &str,
        sealed: &[u8],
    ) -> Result<(), CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        conn.execute(
            "INSERT INTO drafts(host_id, session_id, sealed_text, updated_at_unix_ms)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(host_id,session_id) DO UPDATE SET
                 sealed_text = excluded.sealed_text,
                 updated_at_unix_ms = excluded.updated_at_unix_ms",
            params![host_id, session_id, sealed, crate::util::now_unix_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn get_draft(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> Result<Option<Vec<u8>>, CacheError> {
        self.conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT sealed_text FROM drafts WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    pub(crate) fn delete_draft(&self, host_id: &str, session_id: &str) -> Result<(), CacheError> {
        self.conn.lock().expect("cache mutex").execute(
            "DELETE FROM drafts WHERE host_id=?1 AND session_id=?2",
            params![host_id, session_id],
        )?;
        Ok(())
    }

    pub(crate) fn delete_host_drafts(&self, host_id: &str) -> Result<(), CacheError> {
        self.conn
            .lock()
            .expect("cache mutex")
            .execute("DELETE FROM drafts WHERE host_id=?1", params![host_id])?;
        Ok(())
    }

    fn model_catalog_aad(host_id: &str, agent_id: &str) -> String {
        format!("model_catalog:{host_id}:{agent_id}")
    }

    fn sealed_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> Result<Vec<u8>, CacheError> {
        let bytes = serde_json::to_vec(catalog).map_err(|_| CacheError::Corrupt)?;
        let aad = Self::model_catalog_aad(host_id, agent_id);
        self.seal(aad.as_bytes(), &bytes)
    }

    fn write_model_catalog(
        conn: &Connection,
        host_id: &str,
        agent_id: &str,
        sealed: &[u8],
    ) -> Result<(), CacheError> {
        conn.execute(
            "INSERT INTO model_catalogs(host_id, agent_id, catalog, updated_at_unix_ms)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(host_id,agent_id) DO UPDATE SET
                 catalog = excluded.catalog,
                 updated_at_unix_ms = excluded.updated_at_unix_ms",
            params![host_id, agent_id, sealed, crate::util::now_unix_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn put_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> Result<(), CacheError> {
        let sealed = self.sealed_model_catalog(host_id, agent_id, catalog)?;
        let conn = self.conn.lock().expect("cache mutex");
        Self::write_model_catalog(&conn, host_id, agent_id, &sealed)
    }

    /// Persist a per-Agent model catalog only while the cached session row
    /// still maps that session to the same Agent.
    ///
    /// The mapping check and catalog write share one write transaction, so an
    /// in-flight reassignment A→B can never let a late A load poison Agent A's
    /// shared catalog. Returns `Ok(false)` when the mapping is absent or has
    /// moved; callers treat that as a skipped write, not an error.
    pub(crate) fn put_model_catalog_for_session(
        &self,
        host_id: &str,
        session_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> Result<bool, CacheError> {
        if host_id.is_empty() || session_id.is_empty() || agent_id.is_empty() {
            return Ok(false);
        }
        let sealed = self.sealed_model_catalog(host_id, agent_id, catalog)?;
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT agent_id FROM sessions WHERE host_id=?1 AND session_id=?2",
                params![host_id, session_id],
                |row| row.get(0),
            )
            .optional()?;
        if current.as_deref() != Some(agent_id) {
            return Ok(false);
        }
        Self::write_model_catalog(&tx, host_id, agent_id, &sealed)?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn get_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
    ) -> Result<Option<crate::api::ModelCatalog>, CacheError> {
        let blob: Option<Vec<u8>> = self
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT catalog FROM model_catalogs WHERE host_id=?1 AND agent_id=?2",
                params![host_id, agent_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(blob) = blob else {
            return Ok(None);
        };
        let aad = Self::model_catalog_aad(host_id, agent_id);
        let bytes = self.open_blob(aad.as_bytes(), &blob)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| CacheError::Corrupt)
    }

    #[cfg(any(not(unix), test))]
    pub fn clear(&self) -> Result<(), CacheError> {
        #[cfg(windows)]
        if self.revocation_only {
            return self.release_for_revocation();
        }
        let conn = self.conn.lock().expect("cache mutex");
        conn.execute_batch(
            "DELETE FROM sessions; DELETE FROM commands; DELETE FROM hosts; DELETE FROM history_receipts; DELETE FROM conversation_views; DELETE FROM conversation_messages; DELETE FROM conversation_stages; DELETE FROM conversation_stage_messages; DELETE FROM conversation_recent; DELETE FROM drafts; DELETE FROM model_catalogs;
             UPDATE meta SET value=CAST(value AS INTEGER)+1 WHERE key='cache_generation';",
        )?;
        #[cfg(test)]
        conn.execute_batch("DELETE FROM send_intents;")?;
        Ok(())
    }

    /// Bind outgoing intent to this identity without storing plaintext.
    pub(crate) fn send_intent_digest(&self, text: &str) -> String {
        let mut material = self.key.to_vec();
        material.extend_from_slice(text.as_bytes());
        crate::util::sha256_hex(&material)
    }

    /// Remember a send whose observation ended unknown so an identical resend
    /// recovers the original command instead of creating a second user message.
    #[cfg(test)]
    pub(crate) fn record_send_intent(
        &self,
        host_id: &str,
        session_id: &str,
        digest: &str,
        request_id: &str,
        command_id: &str,
    ) -> Result<(), CacheError> {
        self.conn
            .lock()
            .expect("cache mutex")
            .execute(
                "INSERT INTO send_intents(host_id,session_id,digest,request_id,command_id,created_at_unix_ms) VALUES(?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(host_id,session_id,digest) DO UPDATE SET request_id=excluded.request_id,command_id=excluded.command_id,created_at_unix_ms=excluded.created_at_unix_ms",
                params![
                    host_id,
                    session_id,
                    digest,
                    request_id,
                    command_id,
                    crate::util::now_unix_ms()
                ],
            )?;
        Ok(())
    }

    /// The retained request for an identical send that has not been confirmed
    /// yet, if one is still inside the idempotency window.
    #[cfg(test)]
    pub(crate) fn unresolved_send_intent(
        &self,
        host_id: &str,
        session_id: &str,
        digest: &str,
    ) -> Result<Option<String>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        let now = crate::util::now_unix_ms();
        conn.execute(
            "DELETE FROM send_intents WHERE created_at_unix_ms < ?1",
            params![now - SEND_INTENT_TTL_MS],
        )?;
        Ok(conn
            .query_row(
                "SELECT request_id FROM send_intents WHERE host_id=?1 AND session_id=?2 AND digest=?3",
                params![host_id, session_id, digest],
                |row| row.get(0),
            )
            .optional()?)
    }

    #[cfg(test)]
    pub(crate) fn resolve_send_intent(
        &self,
        host_id: &str,
        session_id: &str,
        digest: &str,
    ) -> Result<(), CacheError> {
        {
            let conn = self.conn.lock().expect("cache mutex");
            conn.execute(
                "DELETE FROM send_intents WHERE host_id=?1 AND session_id=?2 AND digest=?3",
                params![host_id, session_id, digest],
            )?;
        }
        #[cfg(windows)]
        self.release_for_revocation()?;
        Ok(())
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

fn session_aad(key: &SessionKey) -> Vec<u8> {
    serde_json::to_vec(&["session", key.host_id.as_str(), key.session_id.as_str()])
        .expect("string tuple")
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
    fn summary(title: &str) -> SessionSummary {
        SessionSummary::from(whalerein_proto::SessionSummary {
            session_id: "same".into(),
            title: title.into(),
            ..Default::default()
        })
    }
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
    fn host_presence_is_not_restored_and_command_projection_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        let cache = Cache::open(&path, [1; 32]).unwrap();
        cache
            .put_hosts(&[HostInfo {
                host_id: "a".into(),
                online: true,
                protocol_version: 1,
                fingerprint: "fixture".into(),
                ..Default::default()
            }])
            .unwrap();
        assert!(!cache.load_hosts().unwrap()[0].online);
        cache
            .put_command("r", "c", OnlineStatus::Unknown, Some("unavailable"))
            .unwrap();
        assert_eq!(cache.command_counts().unwrap(), (0, 1));
        drop(cache);
        let cache = Cache::open(&path, [1; 32]).unwrap();
        assert!(cache.get_command("r").unwrap().is_some());
        cache.clear().unwrap();
        assert!(cache.get_command("r").unwrap().is_none());
        assert!(cache.load_hosts().unwrap().is_empty());
    }
    #[test]
    fn cache_rejects_tampered_ciphertext_and_future_schemas() {
        let cache = Cache::open_in_memory([1; 32]).unwrap();
        assert!(cache.open_blob(b"a", &[0; 2]).is_err());
        let sealed = cache.seal(b"a", b"x").unwrap();
        assert!(cache.open_blob(b"b", &sealed).is_err());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let cache = Cache::open(&path, [1; 32]).unwrap();
        cache
            .conn
            .lock()
            .unwrap()
            .execute("UPDATE meta SET value='999' WHERE key='schema_version'", [])
            .unwrap();
        drop(cache);
        assert!(Cache::open(&path, [1; 32]).is_err());
    }
    #[test]
    fn recovery_routing_migration_preserves_legacy_rows_and_new_intents_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL); INSERT INTO meta VALUES('schema_version','2'); CREATE TABLE commands(request_id TEXT PRIMARY KEY, command_id TEXT NOT NULL, status TEXT NOT NULL, error_code TEXT, updated_at_unix_ms INTEGER NOT NULL); INSERT INTO commands VALUES('legacy','old-command','unknown',NULL,1);").unwrap();
        drop(conn);
        let cache = Cache::open(&path, [1; 32]).unwrap();
        assert_eq!(
            cache.get_command("legacy").unwrap().unwrap().0,
            "old-command"
        );
        cache
            .record_command_intent("r", "c", "h", "d", "https://access.test/", "")
            .unwrap();
        cache
            .put_command("r", "c", OnlineStatus::HostAccepted, None)
            .unwrap();
        let before = cache.pending_commands().unwrap();
        assert_eq!(before.len(), 2);
        let current = before
            .iter()
            .find(|command| command.request_id == "r")
            .unwrap();
        assert_eq!(current.host_id, "h");
        assert_eq!(current.device_id, "d");
        assert_eq!(current.status, OnlineStatus::HostAccepted);
        drop(cache);
        assert_eq!(
            Cache::open(&path, [1; 32])
                .unwrap()
                .pending_commands()
                .unwrap(),
            before
        );
    }

    #[test]
    fn adds_opaque_draft_storage_to_an_existing_version_two_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
             INSERT INTO meta VALUES('schema_version','2');
             CREATE TABLE commands(request_id TEXT PRIMARY KEY, command_id TEXT NOT NULL, status TEXT NOT NULL, error_code TEXT, updated_at_unix_ms INTEGER NOT NULL);
             INSERT INTO commands VALUES('legacy','old-command','unknown',NULL,1);",
        )
        .unwrap();
        drop(conn);
        let cache = Cache::open(&path, [1; 32]).unwrap();
        assert!(cache.get_draft("h", "s").unwrap().is_none());
        cache.put_draft("h", "s", b"sealed").unwrap();
        assert_eq!(
            cache.get_draft("h", "s").unwrap().as_deref(),
            Some(&b"sealed"[..])
        );
        assert!(cache.get_command("legacy").unwrap().is_some());
        cache.delete_host_drafts("h").unwrap();
        assert!(cache.get_draft("h", "s").unwrap().is_none());
        assert_eq!(
            cache
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT value FROM meta WHERE key='schema_version'",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            SCHEMA_VERSION.to_string()
        );
    }

    #[test]
    fn replacing_the_development_cache_preserves_command_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let cache = Cache::open(&path, [1; 32]).unwrap();
        cache
            .put_command("r", "c", OnlineStatus::HostAccepted, None)
            .unwrap();
        cache
            .conn
            .lock()
            .unwrap()
            .execute("UPDATE meta SET value='1' WHERE key='schema_version'", [])
            .unwrap();
        drop(cache);
        let cache = Cache::open(&path, [1; 32]).unwrap();
        assert!(cache.get_command("r").unwrap().is_some());
        assert_eq!(cache.command_counts().unwrap(), (1, 0));
    }
}

#[cfg(test)]
mod session_list_tests {
    use super::*;

    fn session(session_id: &str, updated_at_unix_ms: i64) -> SessionSummary {
        SessionSummary::from(whalerein_proto::SessionSummary {
            session_id: session_id.into(),
            title: session_id.into(),
            updated_at_unix_ms,
            ..Default::default()
        })
    }

    fn agent_session(session_id: &str, updated_at_unix_ms: i64, agent_id: &str) -> SessionSummary {
        let mut summary = session(session_id, updated_at_unix_ms);
        summary.instance_id = agent_id.to_owned();
        summary
    }

    fn model_catalog(provider: &str) -> crate::api::ModelCatalog {
        crate::api::ModelCatalog {
            default_selection: None,
            groups: vec![crate::api::ModelProvider {
                id: provider.to_owned(),
                name: provider.to_owned(),
                models: Vec::new(),
            }],
            failures: Vec::new(),
            effect_scope: "session".into(),
            complete: true,
        }
    }

    fn backfill_marker(cache: &Cache) -> Option<String> {
        cache
            .conn
            .lock()
            .expect("cache mutex")
            .query_row(
                "SELECT value FROM meta WHERE key='session_agents_backfilled'",
                [],
                |row| row.get(0),
            )
            .ok()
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
    fn partial_upsert_hydrates_the_summary_from_the_preserved_mapping() {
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

        // Out-of-band row: the mapping column is empty but the sealed summary
        // still names Agent A. A partial refresh with no Agent must recover it
        // from the summary and materialize the mapping again.
        cache
            .conn
            .lock()
            .expect("cache mutex")
            .execute(
                "UPDATE sessions SET agent_id='' WHERE host_id='host-1' AND session_id='session-1'",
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
    }

    #[test]
    fn mapping_column_scopes_replacement_when_the_summary_agent_differs() {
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
        assert_eq!(agent_of("row-a"), Some("agent-b"));
        assert_eq!(agent_of("row-b"), Some("agent-a"));
        assert_eq!(
            cache
                .get_session(&SessionKey {
                    host_id: "host-1".into(),
                    session_id: "row-a".into(),
                })
                .unwrap()
                .unwrap()
                .instance_id,
            "agent-b"
        );

        // Scoped replacement follows the mapping column, not the stale sealed
        // summary: row-a (column B) stays, row-b (column A) is removed.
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
            Some("agent-b"),
            "a scoped Agent-A replacement must retain the row mapped to Agent B"
        );
        assert!(
            after.iter().all(|session| session.session_id != "row-b"),
            "a scoped Agent-A replacement must remove the row mapped to Agent A"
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
    fn conditional_model_catalog_write_does_not_poison_a_reassigned_agent() {
        let cache = Cache::open_in_memory([7; 32]).unwrap();
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 1, "agent-a")],
                "remote",
                true,
            )
            .unwrap();
        let catalog_a = model_catalog("provider-a");
        let catalog_b = model_catalog("provider-b");

        assert!(!cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-b", &catalog_b)
            .unwrap());
        assert_eq!(cache.get_model_catalog("host-1", "agent-b").unwrap(), None);
        assert!(cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-a", &catalog_a)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-a").unwrap(),
            Some(catalog_a.clone())
        );

        // Reassign the session while a stale Agent-A write is still in flight.
        cache
            .put_sessions(
                "host-1",
                &[agent_session("session-1", 2, "agent-b")],
                "remote",
                true,
            )
            .unwrap();
        assert!(!cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-a", &catalog_b)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-a").unwrap(),
            Some(catalog_a.clone()),
            "Agent A's shared catalog must not be poisoned by a late write"
        );
        assert!(cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-b", &catalog_b)
            .unwrap());
        assert_eq!(
            cache.get_model_catalog("host-1", "agent-b").unwrap(),
            Some(catalog_b.clone())
        );
        assert!(!cache
            .put_model_catalog_for_session("host-1", "missing", "agent-a", &catalog_a)
            .unwrap());

        cache
            .replace_sessions("host-1", &[], "remote", true)
            .unwrap();
        assert!(!cache
            .put_model_catalog_for_session("host-1", "session-1", "agent-b", &catalog_b)
            .unwrap());
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn path(directory: &Path) -> PathBuf {
        directory.join("cache.sqlite3")
    }

    #[test]
    fn a_replaced_cache_key_is_detected_and_recovery_quarantines_the_old_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = path(directory.path());
        {
            let cache = Cache::open(&path, [1u8; 32]).unwrap();
            cache
                .put_sessions(
                    "host-1",
                    &[crate::api::SessionSummary::from(
                        whalerein_proto::SessionSummary {
                            session_id: "s-1".into(),
                            ..Default::default()
                        },
                    )],
                    "remote",
                    true,
                )
                .unwrap();
        }
        assert!(matches!(
            Cache::open(&path, [2u8; 32]),
            Err(CacheError::InvalidKey)
        ));
        let (cache, rebuilt) = Cache::open_recovering(&path, [2u8; 32]).unwrap();
        assert_eq!(rebuilt, Some(CacheRebuild::KeyMismatch));
        assert!(cache.load_sessions("host-1").unwrap().is_empty());
        let quarantine = directory.path().join("cache.sqlite3.quarantine");
        assert!(quarantine.is_file());
        assert!(std::fs::metadata(&quarantine).unwrap().len() > 0);
    }

    #[test]
    fn a_non_sqlite_file_is_quarantined_and_rebuilt_without_erroring() {
        let directory = tempfile::tempdir().unwrap();
        let path = path(directory.path());
        std::fs::write(&path, b"garbage cache file").unwrap();
        let (cache, rebuilt) = Cache::open_recovering(&path, [3u8; 32]).unwrap();
        assert_eq!(rebuilt, Some(CacheRebuild::CorruptFile));
        assert!(cache.load_sessions("host-1").unwrap().is_empty());
        assert_eq!(
            std::fs::read(directory.path().join("cache.sqlite3.quarantine")).unwrap(),
            b"garbage cache file"
        );
    }

    #[test]
    fn a_fresh_cache_stores_a_tag_and_reopens_with_the_same_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = path(directory.path());
        drop(Cache::open(&path, [4u8; 32]).unwrap());
        let (cache, rebuilt) = Cache::open_recovering(&path, [4u8; 32]).unwrap();
        assert_eq!(rebuilt, None);
        assert!(cache.load_sessions("host-1").unwrap().is_empty());
        assert!(!directory.path().join("cache.sqlite3.quarantine").exists());
    }
}

#[cfg(test)]
mod storage_error_tests {
    use super::*;

    #[test]
    fn cache_errors_and_quarantine_paths_are_explicit() {
        assert!(matches!(
            CacheError::from(rusqlite::Error::QueryReturnedNoRows),
            CacheError::Database
        ));
        let cache = Cache::open_in_memory([1; 32]).unwrap();
        assert_eq!(format!("{cache:?}"), "Cache(..)");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        assert!(matches!(Cache::quarantine(&path), Err(CacheError::Missing)));
        std::fs::write(&path, b"database").unwrap();
        Cache::quarantine(&path).unwrap();
        assert!(dir.path().join("cache.sqlite3.quarantine").is_file());
        assert!(!path.exists());

        std::fs::write(&path, b"database").unwrap();
        std::fs::write(dir.path().join("cache.sqlite3.quarantine"), b"old").unwrap();
        Cache::quarantine(&path).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("cache.sqlite3.quarantine")).unwrap(),
            b"database"
        );
    }

    #[test]
    fn quarantine_removes_stale_sidecars_from_previous_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cache.sqlite3");
        std::fs::write(&path, b"first-db").unwrap();
        std::fs::write(dir.path().join("cache.sqlite3-wal"), b"first-wal").unwrap();
        std::fs::write(dir.path().join("cache.sqlite3-shm"), b"first-shm").unwrap();
        std::fs::write(dir.path().join("cache.sqlite3-journal"), b"first-journal").unwrap();
        Cache::quarantine(&path).unwrap();
        assert!(dir.path().join("cache.sqlite3.quarantine-wal").is_file());
        assert!(dir.path().join("cache.sqlite3.quarantine-shm").is_file());
        assert!(dir
            .path()
            .join("cache.sqlite3.quarantine-journal")
            .is_file());

        // Second quarantine has only a new main file and a new -wal file;
        // stale -shm and -journal from the previous quarantine must be removed
        // and the previous -wal destination must be cleared before renaming.
        std::fs::write(&path, b"second-db").unwrap();
        std::fs::write(dir.path().join("cache.sqlite3-wal"), b"second-wal").unwrap();
        Cache::quarantine(&path).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("cache.sqlite3.quarantine")).unwrap(),
            b"second-db"
        );
        assert_eq!(
            std::fs::read(dir.path().join("cache.sqlite3.quarantine-wal")).unwrap(),
            b"second-wal"
        );
        assert!(!dir.path().join("cache.sqlite3.quarantine-shm").exists());
        assert!(!dir.path().join("cache.sqlite3.quarantine-journal").exists());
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

    #[test]
    fn model_catalog_round_trips_encrypted_per_agent() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(&dir.path().join("cache.sqlite3"), [7u8; 32]).unwrap();
        assert_eq!(cache.get_model_catalog("h1", "agent-a").unwrap(), None);
        let catalog = crate::api::ModelCatalog {
            default_selection: None,
            groups: vec![crate::api::ModelProvider {
                id: "deepseek".into(),
                name: "DeepSeek".into(),
                models: vec![crate::api::ModelEntry {
                    id: "v4".into(),
                    name: "DeepSeek-V4".into(),
                    efforts: vec![],
                    default_effort: String::new(),
                }],
            }],
            failures: vec![],
            effect_scope: "session".into(),
            complete: true,
        };
        cache.put_model_catalog("h1", "agent-a", &catalog).unwrap();
        assert_eq!(
            cache.get_model_catalog("h1", "agent-a").unwrap(),
            Some(catalog)
        );
        assert_eq!(cache.get_model_catalog("h1", "agent-b").unwrap(), None);
        cache.clear().unwrap();
        assert_eq!(cache.get_model_catalog("h1", "agent-a").unwrap(), None);
    }
}
