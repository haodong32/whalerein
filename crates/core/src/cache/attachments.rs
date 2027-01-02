//! Plaintext metadata index for verified local attachment copies.
//!
//! The table stores only opaque routing and verification metadata: the
//! Host-qualified session identity, the Host-derived content cache key, the
//! local file extension, the media type, the plaintext length and SHA-256, and
//! LRU timestamps. It never stores message content, a display filename, a Host
//! path or the local cache path: a caller derives a filename from `ext` inside
//! the shell-approved cache directory. Older binaries ignore the extra table,
//! so creating it is additive and needs no schema-version bump (the same
//! precedent as `drafts` and `session_create_preferences`).

use super::*;

/// Longest accepted Host identity component.
const MAX_IDENTITY_BYTES: usize = 1024;
/// Longest accepted opaque content cache key.
const MAX_CACHE_KEY_BYTES: usize = 128;
/// Longest accepted local filename extension.
const MAX_EXT_BYTES: usize = 16;
/// Longest accepted media type.
const MAX_MEDIA_TYPE_BYTES: usize = 128;
/// Hex length of one SHA-256 plaintext digest.
const SHA256_HEX_BYTES: usize = 64;

/// Every column this module reads, in [`RawAttachmentCacheRecord`] order.
const SELECT_COLUMNS: &str = "host_id,session_id,cache_key,ext,media_type,bytes,sha256,created_at_unix_ms,last_accessed_unix_ms";

/// One verified local attachment copy.
///
/// `cache_key` is the Host-derived stable content key, `sha256` is the verified
/// plaintext digest, and `ext` is a lowercase extension without a dot. The
/// record deliberately carries no filename and no path: the local file layout is
/// owned by the shell-approved cache directory, not by the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentCacheRecord {
    pub host_id: String,
    pub session_id: String,
    pub cache_key: String,
    pub ext: String,
    pub media_type: String,
    pub bytes: u64,
    pub sha256: String,
    pub created_at_unix_ms: i64,
    pub last_accessed_unix_ms: i64,
}

impl AttachmentCacheRecord {
    /// Build one record for a freshly verified local copy.
    ///
    /// `accessed_at_unix_ms` seeds both timestamps; a later hydration touches
    /// only `last_accessed_unix_ms`.
    #[allow(dead_code)] // Convenience for callers that do not spell out every field.
    pub fn new(
        session: &SessionKey,
        cache_key: impl Into<String>,
        ext: impl Into<String>,
        media_type: impl Into<String>,
        bytes: u64,
        sha256: impl Into<String>,
        accessed_at_unix_ms: i64,
    ) -> Self {
        Self {
            host_id: session.host_id.clone(),
            session_id: session.session_id.clone(),
            cache_key: cache_key.into(),
            ext: ext.into(),
            media_type: media_type.into(),
            bytes,
            sha256: sha256.into(),
            created_at_unix_ms: accessed_at_unix_ms,
            last_accessed_unix_ms: accessed_at_unix_ms,
        }
    }

    /// Reject anything that could smuggle content, a path or an unbounded value
    /// into the index. Every failure is the same path-free, content-free error.
    fn validate(&self) -> Result<(), CacheError> {
        validate_identity(&self.host_id)?;
        validate_identity(&self.session_id)?;
        if self.cache_key.is_empty()
            || self.cache_key.len() > MAX_CACHE_KEY_BYTES
            || !self
                .cache_key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric())
        {
            return Err(CacheError::InvalidAttachmentCache);
        }
        if self.ext.is_empty()
            || self.ext.len() > MAX_EXT_BYTES
            || !self
                .ext
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        {
            return Err(CacheError::InvalidAttachmentCache);
        }
        if self.media_type.len() > MAX_MEDIA_TYPE_BYTES
            || !self.media_type.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(CacheError::InvalidAttachmentCache);
        }
        if self.sha256.len() != SHA256_HEX_BYTES
            || !self
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(CacheError::InvalidAttachmentCache);
        }
        if i64::try_from(self.bytes).is_err()
            || self.created_at_unix_ms < 0
            || self.last_accessed_unix_ms < 0
        {
            return Err(CacheError::InvalidAttachmentCache);
        }
        Ok(())
    }
}

/// A Host identity component is opaque but bounded and never a path.
fn validate_identity(value: &str) -> Result<(), CacheError> {
    if value.is_empty()
        || value.len() > MAX_IDENTITY_BYTES
        || value.chars().any(|character| character.is_control())
    {
        return Err(CacheError::InvalidAttachmentCache);
    }
    Ok(())
}

fn validate_timestamp(value: i64) -> Result<(), CacheError> {
    if value < 0 {
        return Err(CacheError::InvalidAttachmentCache);
    }
    Ok(())
}

/// One stored row before `bytes` has been proved to fit the unsigned field.
struct RawAttachmentCacheRecord {
    host_id: String,
    session_id: String,
    cache_key: String,
    ext: String,
    media_type: String,
    bytes: i64,
    sha256: String,
    created_at_unix_ms: i64,
    last_accessed_unix_ms: i64,
}

impl RawAttachmentCacheRecord {
    /// Read one row whose columns follow [`SELECT_COLUMNS`].
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            host_id: row.get(0)?,
            session_id: row.get(1)?,
            cache_key: row.get(2)?,
            ext: row.get(3)?,
            media_type: row.get(4)?,
            bytes: row.get(5)?,
            sha256: row.get(6)?,
            created_at_unix_ms: row.get(7)?,
            last_accessed_unix_ms: row.get(8)?,
        })
    }
}

impl TryFrom<RawAttachmentCacheRecord> for AttachmentCacheRecord {
    type Error = CacheError;

    fn try_from(raw: RawAttachmentCacheRecord) -> Result<Self, CacheError> {
        Ok(Self {
            host_id: raw.host_id,
            session_id: raw.session_id,
            cache_key: raw.cache_key,
            ext: raw.ext,
            media_type: raw.media_type,
            bytes: u64::try_from(raw.bytes).map_err(|_| CacheError::Corrupt)?,
            sha256: raw.sha256,
            created_at_unix_ms: raw.created_at_unix_ms,
            last_accessed_unix_ms: raw.last_accessed_unix_ms,
        })
    }
}

impl Cache {
    /// Insert or replace the index row for one verified local copy.
    ///
    /// The upsert keeps one row per `(host_id, session_id, cache_key)`; a
    /// re-download of the same Host occurrence replaces the extension, media
    /// type, length, digest and timestamps instead of duplicating the row.
    pub fn put_attachment_cache(&self, record: &AttachmentCacheRecord) -> Result<(), CacheError> {
        record.validate()?;
        let bytes = i64::try_from(record.bytes).map_err(|_| CacheError::InvalidAttachmentCache)?;
        self.conn.lock().expect("cache mutex").execute(
            "INSERT INTO attachment_cache(
                 host_id,session_id,cache_key,ext,media_type,bytes,sha256,
                 created_at_unix_ms,last_accessed_unix_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(host_id,session_id,cache_key) DO UPDATE SET
                 ext=excluded.ext,
                 media_type=excluded.media_type,
                 bytes=excluded.bytes,
                 sha256=excluded.sha256,
                 created_at_unix_ms=excluded.created_at_unix_ms,
                 last_accessed_unix_ms=excluded.last_accessed_unix_ms",
            params![
                record.host_id,
                record.session_id,
                record.cache_key,
                record.ext,
                record.media_type,
                bytes,
                record.sha256,
                record.created_at_unix_ms,
                record.last_accessed_unix_ms,
            ],
        )?;
        Ok(())
    }

    /// Read the index row for one exact occurrence, if this device has it.
    pub fn attachment_cache_entry(
        &self,
        host_id: &str,
        session_id: &str,
        cache_key: &str,
    ) -> Result<Option<AttachmentCacheRecord>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM attachment_cache
             WHERE host_id=?1 AND session_id=?2 AND cache_key=?3"
        );
        let raw: Option<RawAttachmentCacheRecord> = conn
            .query_row(&sql, params![host_id, session_id, cache_key], |row| {
                RawAttachmentCacheRecord::read(row)
            })
            .optional()?;
        raw.map(AttachmentCacheRecord::try_from).transpose()
    }

    /// Every index row, most recently accessed first.
    ///
    /// The order is total (`last_accessed` desc, `created_at` desc, `cache_key`
    /// asc) so hydration from this list is deterministic across runs.
    pub fn attachment_cache_entries(&self) -> Result<Vec<AttachmentCacheRecord>, CacheError> {
        let conn = self.conn.lock().expect("cache mutex");
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM attachment_cache
             ORDER BY last_accessed_unix_ms DESC, created_at_unix_ms DESC, cache_key ASC"
        );
        let mut statement = conn.prepare(&sql)?;
        let raw = statement
            .query_map([], RawAttachmentCacheRecord::read)?
            .collect::<Result<Vec<_>, _>>()?;
        raw.into_iter()
            .map(AttachmentCacheRecord::try_from)
            .collect()
    }

    /// Mark one occurrence as used now. Returns false when no row matched.
    pub fn touch_attachment_cache(
        &self,
        host_id: &str,
        session_id: &str,
        cache_key: &str,
        now_unix_ms: i64,
    ) -> Result<bool, CacheError> {
        validate_timestamp(now_unix_ms)?;
        let changed = self.conn.lock().expect("cache mutex").execute(
            "UPDATE attachment_cache SET last_accessed_unix_ms=?4
             WHERE host_id=?1 AND session_id=?2 AND cache_key=?3",
            params![host_id, session_id, cache_key, now_unix_ms],
        )?;
        Ok(changed > 0)
    }

    /// Whether any index row still references `cache_key` (in any Host or session).
    pub fn attachment_cache_has_key(&self, cache_key: &str) -> Result<bool, CacheError> {
        let count: i64 = self.conn.lock().expect("cache mutex").query_row(
            "SELECT COUNT(*) FROM attachment_cache WHERE cache_key=?1",
            params![cache_key],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Drop one index row. Returns false when no row matched.
    ///
    /// Dropping a row is the caller's signal to delete the local file; this
    /// method never touches the filesystem.
    pub fn remove_attachment_cache(
        &self,
        host_id: &str,
        session_id: &str,
        cache_key: &str,
    ) -> Result<bool, CacheError> {
        let changed = self.conn.lock().expect("cache mutex").execute(
            "DELETE FROM attachment_cache
             WHERE host_id=?1 AND session_id=?2 AND cache_key=?3",
            params![host_id, session_id, cache_key],
        )?;
        Ok(changed > 0)
    }

    /// Drop every index row of one Host and return the removed cache keys.
    ///
    /// Only that Host's rows are touched: other paired Hosts keep their index
    /// entries. The read and the delete share one transaction, so the returned
    /// keys are exactly the rows that were removed.
    pub fn remove_attachment_cache_host(&self, host_id: &str) -> Result<Vec<String>, CacheError> {
        validate_identity(host_id)?;
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction()?;
        let keys = {
            let mut statement = tx.prepare(
                "SELECT cache_key FROM attachment_cache WHERE host_id=?1 ORDER BY cache_key ASC",
            )?;
            let rows = statement.query_map(params![host_id], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        tx.execute(
            "DELETE FROM attachment_cache WHERE host_id=?1",
            params![host_id],
        )?;
        tx.commit()?;
        Ok(keys)
    }

    /// Drop every index row and return the removed cache keys.
    ///
    /// Used by identity reset and explicit forget. Production pairings delete
    /// the whole database file, so the returned keys only matter where the
    /// caller also owns the local files.
    pub fn clear_attachment_cache(&self) -> Result<Vec<String>, CacheError> {
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction()?;
        let keys = {
            let mut statement = tx.prepare(
                "SELECT cache_key FROM attachment_cache
                 ORDER BY host_id ASC, session_id ASC, cache_key ASC",
            )?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        tx.execute("DELETE FROM attachment_cache", [])?;
        tx.commit()?;
        Ok(keys)
    }

    /// Total indexed plaintext bytes, the LRU budget input.
    #[allow(dead_code)] // Budget/telemetry surface; the LRU callers trim instead.
    pub fn attachment_cache_bytes(&self) -> Result<u64, CacheError> {
        let total: i64 = self.conn.lock().expect("cache mutex").query_row(
            "SELECT COALESCE(SUM(bytes),0) FROM attachment_cache",
            [],
            |row| row.get(0),
        )?;
        u64::try_from(total).map_err(|_| CacheError::Corrupt)
    }

    /// Evict least-recently-used rows until the index fits `budget_bytes`.
    ///
    /// Rows are evicted oldest first (`last_accessed` asc, then `created_at`
    /// asc, then `cache_key` asc) and the protected `(host_id, session_id,
    /// cache_key)` row is never removed. The budget is soft: when only the
    /// protected row remains and it alone exceeds the budget, the loop stops
    /// without deleting it. The removed rows are returned in eviction order so
    /// the caller can delete their local files; this method never touches the
    /// filesystem.
    pub fn trim_attachment_cache(
        &self,
        budget_bytes: u64,
        protect: Option<(&str, &str, &str)>,
    ) -> Result<Vec<AttachmentCacheRecord>, CacheError> {
        let (protected_host, protected_session, protected_key) = protect.unwrap_or(("", "", ""));
        let mut conn = self.conn.lock().expect("cache mutex");
        let tx = conn.transaction()?;
        let mut evicted = Vec::new();
        loop {
            let total: i64 = tx.query_row(
                "SELECT COALESCE(SUM(bytes),0) FROM attachment_cache",
                [],
                |row| row.get(0),
            )?;
            if u64::try_from(total).map_err(|_| CacheError::Corrupt)? <= budget_bytes {
                break;
            }
            let sql = format!(
                "SELECT {SELECT_COLUMNS} FROM attachment_cache
                 WHERE NOT(host_id=?1 AND session_id=?2 AND cache_key=?3)
                 ORDER BY last_accessed_unix_ms ASC, created_at_unix_ms ASC, cache_key ASC
                 LIMIT 1"
            );
            let raw: Option<RawAttachmentCacheRecord> = tx
                .query_row(
                    &sql,
                    params![protected_host, protected_session, protected_key],
                    RawAttachmentCacheRecord::read,
                )
                .optional()?;
            let Some(raw) = raw else {
                break;
            };
            let record = AttachmentCacheRecord::try_from(raw)?;
            tx.execute(
                "DELETE FROM attachment_cache
                 WHERE host_id=?1 AND session_id=?2 AND cache_key=?3",
                params![record.host_id, record.session_id, record.cache_key],
            )?;
            evicted.push(record);
        }
        tx.commit()?;
        Ok(evicted)
    }

    /// Trim the index with an explicit budget right after the cache is opened.
    ///
    /// `budget_bytes == 0` selects [`ATTACHMENT_CACHE_BYTES`]. The caller owns
    /// the local files, so it must delete the files of the returned rows; this
    /// helper only removes index rows. It is deliberately not called from
    /// [`Cache::initialize_schema`], which cannot know the cache directory.
    #[allow(dead_code)] // At-open self-heal surface; the caller supplies the directory.
    pub fn trim_attachment_cache_at_open(
        &self,
        budget_bytes: u64,
    ) -> Result<Vec<AttachmentCacheRecord>, CacheError> {
        let budget = if budget_bytes == 0 {
            ATTACHMENT_CACHE_BYTES
        } else {
            budget_bytes
        };
        self.trim_attachment_cache(budget, None)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn key(host: &str, session: &str) -> SessionKey {
        SessionKey {
            host_id: host.to_owned(),
            session_id: session.to_owned(),
        }
    }

    fn record(
        host: &str,
        session: &str,
        cache_key: &str,
        bytes: u64,
        created: i64,
        accessed: i64,
    ) -> AttachmentCacheRecord {
        AttachmentCacheRecord {
            host_id: host.to_owned(),
            session_id: session.to_owned(),
            cache_key: cache_key.to_owned(),
            ext: "png".to_owned(),
            media_type: "image/png".to_owned(),
            bytes,
            sha256: SHA.to_owned(),
            created_at_unix_ms: created,
            last_accessed_unix_ms: accessed,
        }
    }

    fn cached() -> Cache {
        Cache::open_in_memory(KEY).unwrap()
    }

    #[test]
    fn round_trips_metadata_and_updates_last_access_monotonically() {
        let cache = cached();
        let entry = AttachmentCacheRecord::new(
            &key("host", "session"),
            "abc123",
            "png",
            "image/png",
            4096,
            SHA,
            1_000,
        );
        cache.put_attachment_cache(&entry).unwrap();

        let stored = cache
            .attachment_cache_entry("host", "session", "abc123")
            .unwrap()
            .expect("stored entry");
        assert_eq!(stored, entry);
        assert_eq!(stored.created_at_unix_ms, 1_000);
        assert_eq!(stored.last_accessed_unix_ms, 1_000);

        assert!(cache
            .touch_attachment_cache("host", "session", "abc123", 2_500)
            .unwrap());
        let touched = cache
            .attachment_cache_entry("host", "session", "abc123")
            .unwrap()
            .expect("touched entry");
        assert_eq!(touched.last_accessed_unix_ms, 2_500);
        assert_eq!(touched.created_at_unix_ms, 1_000);

        assert!(cache
            .remove_attachment_cache("host", "session", "abc123")
            .unwrap());
        assert!(cache
            .attachment_cache_entry("host", "session", "abc123")
            .unwrap()
            .is_none());
        assert!(!cache
            .remove_attachment_cache("host", "session", "abc123")
            .unwrap());
        assert!(!cache
            .touch_attachment_cache("host", "session", "abc123", 3_000)
            .unwrap());
    }

    #[test]
    fn upsert_replaces_metadata_for_the_same_occurrence() {
        let cache = cached();
        let mut entry = record("host", "session", "abc123", 10, 100, 100);
        cache.put_attachment_cache(&entry).unwrap();

        entry.ext = "jpg".to_owned();
        entry.media_type = "image/jpeg".to_owned();
        entry.bytes = 20;
        entry.sha256 = "f".repeat(64);
        entry.created_at_unix_ms = 200;
        entry.last_accessed_unix_ms = 300;
        cache.put_attachment_cache(&entry).unwrap();

        let entries = cache.attachment_cache_entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0], entry);
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 20);
    }

    #[test]
    fn lists_entries_by_recent_access_and_sums_bytes() {
        let cache = cached();
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 0);
        cache
            .put_attachment_cache(&record("host", "s1", "old", 10, 100, 100))
            .unwrap();
        cache
            .put_attachment_cache(&record("host", "s1", "new", 20, 100, 300))
            .unwrap();
        cache
            .put_attachment_cache(&record("host", "s2", "middle", 30, 100, 200))
            .unwrap();
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 60);

        let keys: Vec<String> = cache
            .attachment_cache_entries()
            .unwrap()
            .into_iter()
            .map(|entry| entry.cache_key)
            .collect();
        assert_eq!(keys, vec!["new", "middle", "old"]);

        cache
            .touch_attachment_cache("host", "s1", "old", 400)
            .unwrap();
        let keys: Vec<String> = cache
            .attachment_cache_entries()
            .unwrap()
            .into_iter()
            .map(|entry| entry.cache_key)
            .collect();
        assert_eq!(keys, vec!["old", "new", "middle"]);
    }

    #[test]
    fn trims_the_oldest_rows_to_the_budget_and_keeps_the_protected_row() {
        let cache = cached();
        for (cache_key, bytes, accessed) in [
            ("oldest", 40, 100),
            ("older", 40, 200),
            ("newer", 40, 300),
            ("newest", 40, 400),
        ] {
            cache
                .put_attachment_cache(&record("host", "s1", cache_key, bytes, accessed, accessed))
                .unwrap();
        }
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 160);

        let evicted = cache
            .trim_attachment_cache(100, Some(("host", "s1", "newest")))
            .unwrap();
        let keys: Vec<&str> = evicted
            .iter()
            .map(|entry| entry.cache_key.as_str())
            .collect();
        assert_eq!(keys, vec!["oldest", "older"]);
        assert!(cache.attachment_cache_bytes().unwrap() <= 100);
        assert!(cache
            .attachment_cache_entry("host", "s1", "newest")
            .unwrap()
            .is_some());
        assert!(cache
            .attachment_cache_entry("host", "s1", "newer")
            .unwrap()
            .is_some());
    }

    #[test]
    fn trim_stops_when_only_the_protected_row_exceeds_the_budget() {
        let cache = cached();
        cache
            .put_attachment_cache(&record("host", "s1", "only", 500, 100, 100))
            .unwrap();

        let evicted = cache
            .trim_attachment_cache(10, Some(("host", "s1", "only")))
            .unwrap();
        assert!(evicted.is_empty());
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 500);
        assert!(cache
            .attachment_cache_entry("host", "s1", "only")
            .unwrap()
            .is_some());
    }

    #[test]
    fn trim_at_open_uses_the_default_budget_only_for_zero() {
        let cache = cached();
        cache
            .put_attachment_cache(&record("host", "s1", "small", 10, 100, 100))
            .unwrap();
        // A zero budget selects the packaged default, so a small row survives.
        assert!(cache.trim_attachment_cache_at_open(0).unwrap().is_empty());
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 10);
        // An explicit budget below the row total evicts it.
        let evicted = cache.trim_attachment_cache_at_open(5).unwrap();
        assert_eq!(evicted.len(), 1);
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 0);
    }

    #[test]
    fn removing_one_host_keeps_the_other_hosts_rows() {
        let cache = cached();
        cache
            .put_attachment_cache(&record("host-a", "s1", "a1", 10, 100, 100))
            .unwrap();
        cache
            .put_attachment_cache(&record("host-a", "s2", "a2", 10, 100, 200))
            .unwrap();
        cache
            .put_attachment_cache(&record("host-b", "s1", "b1", 10, 100, 300))
            .unwrap();

        let removed = cache.remove_attachment_cache_host("host-a").unwrap();
        assert_eq!(removed, vec!["a1".to_owned(), "a2".to_owned()]);
        let remaining: Vec<String> = cache
            .attachment_cache_entries()
            .unwrap()
            .into_iter()
            .map(|entry| entry.cache_key)
            .collect();
        assert_eq!(remaining, vec!["b1"]);
        assert!(cache
            .remove_attachment_cache_host("host-a")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn clearing_removes_every_row_and_reports_every_key() {
        let cache = cached();
        cache
            .put_attachment_cache(&record("host-a", "s1", "a1", 10, 100, 100))
            .unwrap();
        cache
            .put_attachment_cache(&record("host-b", "s1", "b1", 10, 100, 200))
            .unwrap();

        let removed = cache.clear_attachment_cache().unwrap();
        assert_eq!(removed, vec!["a1".to_owned(), "b1".to_owned()]);
        assert!(cache.attachment_cache_entries().unwrap().is_empty());
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 0);
        assert!(cache.clear_attachment_cache().unwrap().is_empty());
    }

    #[test]
    fn rejects_malformed_or_content_bearing_records() {
        let cache = cached();
        let base = record("host", "session", "abc123", 10, 100, 100);

        let mut cases: Vec<(&str, AttachmentCacheRecord)> = Vec::new();
        let mut empty_host = base.clone();
        empty_host.host_id.clear();
        cases.push(("empty host", empty_host));
        let mut empty_session = base.clone();
        empty_session.session_id.clear();
        cases.push(("empty session", empty_session));
        let mut oversized_host = base.clone();
        oversized_host.host_id = "h".repeat(MAX_IDENTITY_BYTES + 1);
        cases.push(("oversized host", oversized_host));
        let long_key = "k".repeat(MAX_CACHE_KEY_BYTES + 1);
        for cache_key in [
            "",
            "with/slash",
            "with-dash",
            "with space",
            long_key.as_str(),
        ] {
            let mut entry = base.clone();
            entry.cache_key = cache_key.to_owned();
            cases.push(("bad cache key", entry));
        }
        let long_ext = "e".repeat(MAX_EXT_BYTES + 1);
        for ext in ["", "PNG", "pn g", "p.ng", "p/ng", long_ext.as_str()] {
            let mut entry = base.clone();
            entry.ext = ext.to_owned();
            cases.push(("bad ext", entry));
        }
        let long_media_type = "m".repeat(MAX_MEDIA_TYPE_BYTES + 1);
        for media_type in [long_media_type.as_str(), "image/png\n", "image png"] {
            let mut entry = base.clone();
            entry.media_type = media_type.to_owned();
            cases.push(("bad media type", entry));
        }
        let short_sha = "a".repeat(63);
        let uppercase_sha = "A".repeat(64);
        let non_hex_sha = "g".repeat(64);
        for sha256 in [
            "",
            short_sha.as_str(),
            uppercase_sha.as_str(),
            non_hex_sha.as_str(),
        ] {
            let mut entry = base.clone();
            entry.sha256 = sha256.to_owned();
            cases.push(("bad sha256", entry));
        }
        let mut overflowing = base.clone();
        overflowing.bytes = u64::MAX;
        cases.push(("oversized bytes", overflowing));
        let mut negative_created = base.clone();
        negative_created.created_at_unix_ms = -1;
        cases.push(("negative created", negative_created));
        let mut negative_accessed = base.clone();
        negative_accessed.last_accessed_unix_ms = -1;
        cases.push(("negative accessed", negative_accessed));

        for (label, entry) in cases {
            assert!(
                matches!(
                    cache.put_attachment_cache(&entry),
                    Err(CacheError::InvalidAttachmentCache)
                ),
                "{label} was accepted"
            );
        }
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 0);
    }

    #[test]
    fn rejects_negative_touch_timestamps() {
        let cache = cached();
        cache
            .put_attachment_cache(&record("host", "s1", "abc123", 10, 100, 100))
            .unwrap();
        assert!(matches!(
            cache.touch_attachment_cache("host", "s1", "abc123", -5),
            Err(CacheError::InvalidAttachmentCache)
        ));
        assert_eq!(
            cache
                .attachment_cache_entry("host", "s1", "abc123")
                .unwrap()
                .unwrap()
                .last_accessed_unix_ms,
            100
        );
    }

    #[test]
    fn stores_no_display_name_or_path_column() {
        let cache = cached();
        // A safe extension round-trips as metadata; there is nowhere to put a
        // display filename or a filesystem path.
        cache
            .put_attachment_cache(&record("host", "s1", "abc123", 10, 100, 100))
            .unwrap();
        let stored = cache
            .attachment_cache_entry("host", "s1", "abc123")
            .unwrap()
            .expect("stored");
        assert_eq!(stored.ext, "png");
        assert!(!stored.ext.contains('.'));
        assert!(!stored.ext.contains('/'));

        let columns: Vec<String> = cache
            .conn
            .lock()
            .unwrap()
            .prepare("PRAGMA table_info(attachment_cache)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            columns,
            vec![
                "host_id",
                "session_id",
                "cache_key",
                "ext",
                "media_type",
                "bytes",
                "sha256",
                "created_at_unix_ms",
                "last_accessed_unix_ms",
            ]
        );
        assert!(!columns.iter().any(|column| column == "name"));
        assert!(!columns.iter().any(|column| column.contains("path")));
    }

    /// Build a minimal cache file that predates the attachment table.
    fn legacy_version_five_cache(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
             INSERT INTO meta VALUES('schema_version','5');
             CREATE TABLE commands(request_id TEXT PRIMARY KEY, command_id TEXT NOT NULL, status TEXT NOT NULL, error_code TEXT, updated_at_unix_ms INTEGER NOT NULL);
             INSERT INTO commands VALUES('legacy','old-command','unknown',NULL,1);",
        )
        .unwrap();
    }

    #[test]
    fn additive_open_creates_the_table_and_preserves_existing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        legacy_version_five_cache(&path);

        let cache = Cache::open(&path, KEY).unwrap();
        // The table is created in the same schema transaction as every other
        // additive table, so a fresh row can be stored immediately.
        assert_eq!(cache.attachment_cache_bytes().unwrap(), 0);
        assert!(cache.get_command("legacy").unwrap().is_some());
        cache.put_draft("host", "session", b"sealed").unwrap();
        cache
            .put_attachment_cache(&record("host", "session", "abc123", 10, 100, 100))
            .unwrap();
        drop(cache);

        let cache = Cache::open(&path, KEY).unwrap();
        assert!(cache.get_command("legacy").unwrap().is_some());
        assert_eq!(
            cache.get_draft("host", "session").unwrap().as_deref(),
            Some(&b"sealed"[..])
        );
        assert!(cache
            .attachment_cache_entry("host", "session", "abc123")
            .unwrap()
            .is_some());
        assert_eq!(
            cache
                .conn
                .lock()
                .unwrap()
                .query_row(
                    "SELECT value FROM meta WHERE key='schema_version'",
                    [],
                    |row| { row.get::<_, String>(0) }
                )
                .unwrap(),
            SCHEMA_VERSION.to_string()
        );
    }

    #[test]
    fn deleting_one_host_keeps_other_hosts_attachment_rows() {
        let cache = cached();
        cache
            .put_attachment_cache(&record("host-a", "s1", "a1", 10, 100, 100))
            .unwrap();
        cache
            .put_attachment_cache(&record("host-b", "s1", "b1", 10, 100, 100))
            .unwrap();

        cache.delete_host("host-a").unwrap();
        assert!(cache
            .attachment_cache_entry("host-a", "s1", "a1")
            .unwrap()
            .is_none());
        assert!(cache
            .attachment_cache_entry("host-b", "s1", "b1")
            .unwrap()
            .is_some());
    }
}
