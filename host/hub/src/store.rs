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
//! * Journal results are limited to the explicit control allowlist
//!   ([`crate::OperationKind::persists_result`]): create/fork/send/control
//!   receipts needed for recovery and lifecycle. Query/read results (history
//!   pages, queue snapshots, attachment pulls, message-reply evidence, catalogs)
//!   are operational traffic and are never written here; a retried safe read
//!   re-executes against the source. Schema migration 14 scrubs any legacy
//!   content-bearing journal results while preserving control recovery rows.
//! * Every row is namespaced by `authority`; queries always filter on it.
//!
//! [`std::fmt::Debug`] for the store and for rows that hold internal
//! identifiers is redacted: no path, endpoint fingerprint, native guard or
//! native identifier is printed.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};

use crate::state_acl::{secure_state_directory, secure_state_file};
use crate::types::ServiceMode;
use crate::util::now_unix_ms;

mod agents;
mod attachments;
mod grants;
mod journal;
mod migrations;
pub(crate) mod presence;
mod sessions;

pub(crate) use agents::display_segment;
pub use agents::{Availability, InstanceRow};
pub use attachments::{AttachmentObjectRow, AttachmentRow};
use grants::mode_key;
pub use grants::GrantRow;
pub use journal::{Admission, ApprovalAdmission, JournalRow, JournalState, NewJournal};
use migrations::sqlite_sidecar;
pub use migrations::SCHEMA_VERSION;
pub use sessions::{ApprovalRow, QuestionRow, SessionRow};

/// Failure of the operational store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite failure: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("on-disk schema version {found} is newer than supported {supported}")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("stored row is corrupt: {0}")]
    Corrupt(String),
}

impl StoreError {
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                )
        )
    }
}

type StoreResult<T> = Result<T, StoreError>;

/// Callback installed by tests to pause a catalog read after its rows were
/// loaded and before the authority generation is read.
#[cfg(test)]
type CatalogReadHook = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Callback installed by tests to pause `set_instance_availability` between
/// its read and its write, exposing the transaction upgrade window.
#[cfg(test)]
type AvailabilityWriteHook = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Transactional operational store.
pub struct Store {
    conn: Mutex<Connection>,
    path: PathBuf,
    #[cfg(test)]
    catalog_read_hook: Mutex<Option<CatalogReadHook>>,
    #[cfg(test)]
    availability_write_hook: Mutex<Option<AvailabilityWriteHook>>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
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
            #[cfg(test)]
            catalog_read_hook: Mutex::new(None),
            #[cfg(test)]
            availability_write_hook: Mutex::new(None),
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

    /// Pause a catalog read after its rows were loaded and before the
    /// authority generation is read.
    #[cfg(test)]
    pub(crate) fn set_catalog_read_hook(
        &self,
        hook: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    ) {
        *self
            .catalog_read_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    #[cfg(test)]
    fn run_catalog_read_hook(&self) {
        let hook = self
            .catalog_read_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(not(test))]
    fn run_catalog_read_hook(&self) {}

    /// Pause `set_instance_availability` between its read and its write.
    #[cfg(test)]
    pub(crate) fn set_availability_write_hook(&self, hook: Option<AvailabilityWriteHook>) {
        *self
            .availability_write_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = hook;
    }

    #[cfg(test)]
    fn run_availability_write_hook(&self) {
        let hook = self
            .availability_write_hook
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook();
        }
    }

    #[cfg(not(test))]
    fn run_availability_write_hook(&self) {}

    /// Path of the database file. Diagnostics must not print it.
    pub fn path(&self) -> &Path {
        &self.path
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
}

#[cfg(test)]
mod tests;
