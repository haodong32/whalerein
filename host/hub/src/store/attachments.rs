//! Attachment handle bindings and encrypted object-cache metadata.

use std::fmt;

use rusqlite::{params, OptionalExtension};

use super::{Store, StoreResult};
use crate::util::now_unix_ms;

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

impl Store {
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
