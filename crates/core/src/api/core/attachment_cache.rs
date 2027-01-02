//! Core-owned persistent attachment cache.
//!
//! Verified attachment bytes live in a directory the shell points Core at
//! (iOS: `Library/Caches/WhaleRein/<instance>/attachments`), and a plaintext
//! metadata row points at them. The row stores only an opaque content key, a
//! media type, an extension whitelisted for that media type, the plaintext
//! digest, the byte count and timestamps: never a display name, a chat
//! transcript or a Host path.
//!
//! The budget is Core's own (200 MiB): each commit evicts the least recently
//! used rows and deletes their files, and opening the cache drops rows whose
//! file the system already reclaimed. That self-heal is what makes a relaunch
//! show a cached image immediately and a reclaimed one as "not downloaded"
//! instead of a broken local path.

use std::path::{Path, PathBuf};

use super::*;
use crate::cache::{AttachmentCacheRecord, ATTACHMENT_CACHE_BYTES};

/// One verified attachment copy as the projection layer sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedAttachmentRecord {
    pub host_id: String,
    pub session_id: String,
    pub cache_key: String,
    pub ext: String,
    pub media_type: String,
    pub bytes: u64,
    pub sha256: String,
    /// Absolute path of the verified local file.
    pub local_path: String,
    pub last_accessed_unix_ms: i64,
}

/// One verified commit to persist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentCacheWrite {
    pub host_id: String,
    pub session_id: String,
    pub cache_key: String,
    pub ext: String,
    pub media_type: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Deterministic cache filename for one verified copy.
///
/// `cache_key` is a lowercase hex digest and `ext` is validated by the cache
/// layer, so the derived name cannot escape the cache directory.
pub(crate) fn attachment_cache_file_name(cache_key: &str, ext: &str) -> String {
    if ext.is_empty() {
        cache_key.to_owned()
    } else {
        format!("{cache_key}.{ext}")
    }
}

impl Core {
    /// The directory Core owns for verified attachment copies, when configured.
    pub fn attachment_cache_dir(&self) -> Option<&Path> {
        self.attachment_cache_dir.as_deref()
    }

    /// Keep the configured attachment cache directory, creating it privately.
    ///
    /// Used by the FFI shell constructor, which is the only layer that can
    /// derive a purgeable platform cache path.
    #[cfg_attr(not(feature = "ffi"), allow(dead_code))]
    ///
    /// An unusable directory degrades to the in-memory transfer state instead of
    /// failing the whole client: caching is an optimization, and a client with
    /// no writable cache can still stream bytes for the current session.
    pub(crate) fn configure_attachment_cache_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.attachment_cache_dir = match dir {
            Some(dir) if dir.is_absolute() => match create_private_directory(&dir) {
                Ok(()) => Some(dir),
                Err(_) => None,
            },
            _ => None,
        };
        self
    }

    fn attachment_cache(&self) -> CoreResult<Option<(PathBuf, std::sync::Arc<Cache>)>> {
        let Some(dir) = self.attachment_cache_dir.clone() else {
            return Ok(None);
        };
        let cache = self.cache()?;
        Ok(Some((dir, cache)))
    }

    /// Every verified copy Core still holds on disk.
    ///
    /// Rows whose file the system reclaimed are dropped here: the shell then
    /// treats the occurrence as not downloaded and can fetch it again with a
    /// fresh authority.
    pub fn cached_attachments(&self) -> CoreResult<Vec<CachedAttachmentRecord>> {
        let Some((dir, cache)) = self.attachment_cache()? else {
            return Ok(Vec::new());
        };
        let mut live = Vec::new();
        let mut stale = Vec::new();
        for record in cache.attachment_cache_entries()? {
            let path = dir.join(attachment_cache_file_name(&record.cache_key, &record.ext));
            if path.is_file() {
                live.push(CachedAttachmentRecord {
                    host_id: record.host_id.clone(),
                    session_id: record.session_id.clone(),
                    cache_key: record.cache_key.clone(),
                    ext: record.ext.clone(),
                    media_type: record.media_type.clone(),
                    bytes: record.bytes,
                    sha256: record.sha256.clone(),
                    local_path: path.to_string_lossy().into_owned(),
                    last_accessed_unix_ms: record.last_accessed_unix_ms,
                });
            } else {
                stale.push(record);
            }
        }
        for record in stale {
            let _ = cache.remove_attachment_cache(
                &record.host_id,
                &record.session_id,
                &record.cache_key,
            );
        }
        let evicted = self.enforce_attachment_cache_budget(&cache, &dir, None)?;
        if !evicted.is_empty() {
            let evicted_keys: std::collections::HashSet<(&str, &str, &str)> = evicted
                .iter()
                .map(|record| {
                    (
                        record.host_id.as_str(),
                        record.session_id.as_str(),
                        record.cache_key.as_str(),
                    )
                })
                .collect();
            live.retain(|record| {
                !evicted_keys.contains(&(
                    record.host_id.as_str(),
                    record.session_id.as_str(),
                    record.cache_key.as_str(),
                ))
            });
        }
        Ok(live)
    }

    /// Persist one verified copy and evict the least recently used overflow.
    pub fn record_cached_attachment(&self, write: &AttachmentCacheWrite) -> CoreResult<()> {
        let Some((dir, cache)) = self.attachment_cache()? else {
            return Ok(());
        };
        let now = crate::util::now_unix_ms();
        let record = AttachmentCacheRecord {
            host_id: write.host_id.clone(),
            session_id: write.session_id.clone(),
            cache_key: write.cache_key.clone(),
            ext: write.ext.clone(),
            media_type: write.media_type.clone(),
            bytes: write.bytes,
            sha256: write.sha256.clone(),
            created_at_unix_ms: now,
            last_accessed_unix_ms: now,
        };
        cache.put_attachment_cache(&record)?;
        let _ = self.enforce_attachment_cache_budget(
            &cache,
            &dir,
            Some((&record.host_id, &record.session_id, &record.cache_key)),
        )?;
        Ok(())
    }

    /// Mark one cached copy as just used.
    pub fn touch_cached_attachment(&self, key: &SessionKey, cache_key: &str) -> CoreResult<()> {
        let Some((_, cache)) = self.attachment_cache()? else {
            return Ok(());
        };
        let now = crate::util::now_unix_ms();
        let _ = cache.touch_attachment_cache(&key.host_id, &key.session_id, cache_key, now)?;
        Ok(())
    }

    /// Forget one cached copy and delete its file when no other row references
    /// the same content key.
    pub fn forget_cached_attachment(&self, key: &SessionKey, cache_key: &str) -> CoreResult<()> {
        let Some((dir, cache)) = self.attachment_cache()? else {
            return Ok(());
        };
        let record = cache.attachment_cache_entry(&key.host_id, &key.session_id, cache_key)?;
        let _ = cache.remove_attachment_cache(&key.host_id, &key.session_id, cache_key)?;
        if let Some(record) = record {
            if !cache.attachment_cache_has_key(&record.cache_key)? {
                let path = dir.join(attachment_cache_file_name(&record.cache_key, &record.ext));
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(())
    }

    /// Drop every cached copy of the given Hosts and delete their files when no
    /// remaining Host still references the same content key.
    pub fn clear_cached_attachments_for_hosts(&self, hosts: &[String]) -> CoreResult<()> {
        let Some((dir, cache)) = self.attachment_cache()? else {
            return Ok(());
        };
        for host in hosts {
            for cache_key in cache.remove_attachment_cache_host(host)? {
                if !cache.attachment_cache_has_key(&cache_key)? {
                    remove_cached_file(&dir, &cache_key);
                }
            }
        }
        Ok(())
    }

    /// Drop every cached attachment (identity reset / forget device).
    ///
    /// The cache database may be unavailable here by design: revocation writes
    /// a confirmed marker (so `self.cache()` fails closed) and then unlinks
    /// `cache.sqlite3`. Verified bytes live in Core's owned attachment
    /// directory, not in that database, so the sweep also walks the directory
    /// directly and deletes everything in it independently of the cache
    /// handle. A failure to remove a remaining entry is surfaced instead of
    /// silently reporting a clean reset.
    pub fn clear_cached_attachments(&self) -> CoreResult<()> {
        let Some(dir) = self.attachment_cache_dir.clone() else {
            return Ok(());
        };
        if let Ok(Some((row_dir, cache))) = self.attachment_cache() {
            if let Ok(cache_keys) = cache.clear_attachment_cache() {
                for cache_key in cache_keys {
                    remove_cached_file(&row_dir, &cache_key);
                }
            }
        }
        sweep_attachment_cache_directory(&dir)
    }

    /// Evict least-recently-used copies until the row budget fits, deleting the
    /// files of evicted rows whose content key is no longer referenced by any
    /// remaining row. The protected key is the commit that just happened, so a
    /// large image is never evicted by its own write.
    fn enforce_attachment_cache_budget(
        &self,
        cache: &Cache,
        dir: &Path,
        protect: Option<(&str, &str, &str)>,
    ) -> CoreResult<Vec<AttachmentCacheRecord>> {
        let evicted = cache.trim_attachment_cache(ATTACHMENT_CACHE_BYTES, protect)?;
        for record in &evicted {
            if !cache.attachment_cache_has_key(&record.cache_key)? {
                let path = dir.join(attachment_cache_file_name(&record.cache_key, &record.ext));
                let _ = std::fs::remove_file(path);
            }
        }
        Ok(evicted)
    }
}

/// Delete the verified file of one removed cache row.
///
/// The row exposes only the content key; the file carries the media extension,
/// so every `<key>.<ext>` sibling is swept.
fn remove_cached_file(dir: &Path, cache_key: &str) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == cache_key || name.starts_with(&format!("{cache_key}.")) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Remove every Core-owned entry in the attachment cache directory.
///
/// Works without opening the cache database, so it still runs after
/// revocation has fenced/unlinked that database. A missing directory is
/// already swept; any entry that could not be removed is an error.
fn sweep_attachment_cache_directory(dir: &Path) -> CoreResult<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(CoreError::Unavailable(format!(
                "could not read cached attachments for reset: {error}"
            )))
        }
    };
    let mut failed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let result = match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => std::fs::remove_dir_all(&path),
            _ => std::fs::remove_file(&path),
        };
        if result.is_err() && path.exists() {
            failed += 1;
        }
    }
    if failed > 0 {
        return Err(CoreError::Unavailable(format!(
            "could not sweep {failed} cached attachment entries during reset"
        )));
    }
    Ok(())
}

/// Create one private directory, tolerating an existing one.
#[cfg_attr(not(feature = "ffi"), allow(dead_code))]
fn create_private_directory(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
