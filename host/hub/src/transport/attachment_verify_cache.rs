//! Short-lived in-memory cache of Access attachment verify outcomes.
//!
//! Every cache hit used to call the provider-backed verify route. During a
//! burst of opens for one attachment that multiplies Access and COS QPS for no
//! security benefit: the Host still re-runs every authorization check on the
//! open, and the verify only proves that the object still exists. A short TTL
//! positive cache (default 30 s) and a shorter negative cache (default 15 s for
//! 404/409) keep the safety properties while bounding provider traffic.
//!
//! The cache is keyed by the Access object id, bounded to a fixed number of
//! entries and swept on insert. Local invalidation always removes the entry so
//! a dead object is not hidden by a positive result.

use std::collections::HashMap;
use std::sync::Mutex;

use super::access::VerifyOutcome;

/// One cached verify result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    outcome: VerifyOutcome,
    expires_at_unix_ms: i64,
    inserted_at_unix_ms: i64,
}

/// Bounded verify result cache.
#[derive(Debug)]
pub struct AttachmentVerifyCache {
    entries: Mutex<HashMap<String, Entry>>,
    positive_ttl_ms: i64,
    negative_ttl_ms: i64,
    capacity: usize,
}

impl AttachmentVerifyCache {
    pub fn new(positive_ttl_ms: i64, negative_ttl_ms: i64, capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            positive_ttl_ms: positive_ttl_ms.max(0),
            negative_ttl_ms: negative_ttl_ms.max(0),
            capacity: capacity.max(1),
        }
    }

    /// Read one unexpired outcome. Expired entries are removed on read.
    pub fn get(&self, object_id: &str, now_unix_ms: i64) -> Option<VerifyOutcome> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match entries.get(object_id) {
            Some(entry) if entry.expires_at_unix_ms > now_unix_ms => Some(entry.outcome),
            Some(_) => {
                entries.remove(object_id);
                None
            }
            None => None,
        }
    }

    /// Insert one outcome and keep the map bounded.
    pub fn insert(&self, object_id: &str, outcome: VerifyOutcome, now_unix_ms: i64) {
        let ttl = match outcome {
            VerifyOutcome::Found => self.positive_ttl_ms,
            VerifyOutcome::Missing | VerifyOutcome::Mismatch => self.negative_ttl_ms,
        };
        if ttl <= 0 {
            return;
        }
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, entry| entry.expires_at_unix_ms > now_unix_ms);
        if entries.len() >= self.capacity {
            // Bounded memory: drop the oldest entry even when nothing is
            // expired. Workloads with more than `capacity` live objects will
            // simply verify more often instead of growing without bound.
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, entry)| entry.inserted_at_unix_ms)
                .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(
            object_id.to_string(),
            Entry {
                outcome,
                expires_at_unix_ms: now_unix_ms.saturating_add(ttl),
                inserted_at_unix_ms: now_unix_ms,
            },
        );
    }

    /// Forget one object after a local dead row or explicit cleanup.
    pub fn invalidate(&self, object_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(object_id);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positive_and_negative_results_expire_independently() {
        let cache = AttachmentVerifyCache::new(30_000, 15_000, 8);
        cache.insert("a", VerifyOutcome::Found, 1_000);
        cache.insert("b", VerifyOutcome::Missing, 1_000);
        assert_eq!(cache.get("a", 1_001), Some(VerifyOutcome::Found));
        assert_eq!(cache.get("b", 1_001), Some(VerifyOutcome::Missing));
        assert_eq!(cache.get("a", 31_000), None);
        assert_eq!(cache.get("b", 16_000), None);
        assert_eq!(cache.len(), 0, "expired reads sweep the entry");
    }

    #[test]
    fn the_cache_is_bounded_and_evicts_the_oldest_entry() {
        let cache = AttachmentVerifyCache::new(60_000, 15_000, 3);
        for (index, object) in ["a", "b", "c", "d"].iter().enumerate() {
            cache.insert(object, VerifyOutcome::Found, 1_000 + index as i64);
        }
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get("a", 1_010), None);
        assert!(cache.get("d", 1_010).is_some());
    }

    #[test]
    fn disabled_or_zero_ttl_results_are_never_cached() {
        let cache = AttachmentVerifyCache::new(0, 0, 8);
        cache.insert("a", VerifyOutcome::Found, 1_000);
        assert_eq!(cache.get("a", 1_001), None);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn invalidation_removes_a_positive_result() {
        let cache = AttachmentVerifyCache::new(30_000, 15_000, 8);
        cache.insert("a", VerifyOutcome::Found, 1_000);
        cache.invalidate("a");
        assert_eq!(cache.get("a", 1_001), None);
    }
}
