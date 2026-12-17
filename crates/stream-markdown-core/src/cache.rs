//! Bounded `(language, code hash)` highlight cache.
//!
//! A classic intrusive doubly linked list over a slab keeps every operation
//! O(1) without extra dependencies: `get` moves an entry to the front, `insert`
//! appends at the front and evicts the tail once the capacity is exceeded.

use std::collections::HashMap;

use crate::ir::HighlightSpan;

/// Observable cache counters; hosts and benchmarks use them to assert the
/// closed-code-block hit rate stays at 100 %.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HighlightCacheStats {
    /// Lookups that produced a hit.
    pub hits: u64,
    /// Lookups that missed.
    pub misses: u64,
}

impl HighlightCacheStats {
    /// Total lookups recorded.
    #[must_use]
    pub fn lookups(&self) -> u64 {
        self.hits + self.misses
    }

    /// Hit rate in `0.0..=1.0`; `0.0` before the first lookup.
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        let lookups = self.lookups();
        if lookups == 0 {
            0.0
        } else {
            self.hits as f64 / lookups as f64
        }
    }
}

/// Default number of cached code blocks.
pub(crate) const DEFAULT_CAPACITY: usize = 256;

#[derive(Debug)]
struct Entry {
    key: (String, u64),
    value: Vec<HighlightSpan>,
    prev: Option<u32>,
    next: Option<u32>,
}

/// Intrusive LRU map from `(canonical language, code hash)` to spans.
#[derive(Debug)]
pub(crate) struct HighlightCache {
    capacity: usize,
    map: HashMap<(String, u64), u32>,
    entries: Vec<Entry>,
    free: Vec<u32>,
    head: Option<u32>,
    tail: Option<u32>,
    stats: HighlightCacheStats,
}

impl HighlightCache {
    /// Create a cache holding at most `capacity` entries (clamped to >= 1).
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            map: HashMap::new(),
            entries: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            stats: HighlightCacheStats::default(),
        }
    }

    /// Number of live entries.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    /// Configured capacity.
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// Snapshot of the hit/miss counters.
    pub(crate) fn stats(&self) -> HighlightCacheStats {
        self.stats.clone()
    }

    /// Clear the hit/miss counters, keeping cached entries.
    pub(crate) fn reset_stats(&mut self) {
        self.stats = HighlightCacheStats::default();
    }

    /// Look up `key`, recording a hit or a miss.
    pub(crate) fn get(&mut self, key: &(String, u64)) -> Option<&[HighlightSpan]> {
        match self.map.get(key).copied() {
            Some(index) => {
                self.stats.hits += 1;
                self.move_to_front(index);
                Some(&self.entries[index as usize].value)
            }
            None => {
                self.stats.misses += 1;
                None
            }
        }
    }

    /// Insert `value` for `key`, evicting the least recently used entry.
    pub(crate) fn insert(&mut self, key: (String, u64), value: Vec<HighlightSpan>) {
        if let Some(&index) = self.map.get(&key) {
            self.entries[index as usize].value = value;
            self.move_to_front(index);
            return;
        }
        if self.map.len() >= self.capacity {
            self.evict_tail();
        }
        let index = match self.free.pop() {
            Some(index) => {
                self.entries[index as usize] = Entry {
                    key: key.clone(),
                    value,
                    prev: None,
                    next: None,
                };
                index
            }
            None => {
                let index = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
                self.entries.push(Entry {
                    key: key.clone(),
                    value,
                    prev: None,
                    next: None,
                });
                index
            }
        };
        self.map.insert(key, index);
        self.attach_front(index);
    }

    fn attach_front(&mut self, index: u32) {
        let previous_head = self.head;
        {
            let entry = &mut self.entries[index as usize];
            entry.prev = None;
            entry.next = previous_head;
        }
        if let Some(head) = previous_head {
            self.entries[head as usize].prev = Some(index);
        } else {
            self.tail = Some(index);
        }
        self.head = Some(index);
    }

    fn detach(&mut self, index: u32) {
        let (prev, next) = {
            let entry = &self.entries[index as usize];
            (entry.prev, entry.next)
        };
        match prev {
            Some(prev) => self.entries[prev as usize].next = next,
            None => self.head = next,
        }
        match next {
            Some(next) => self.entries[next as usize].prev = prev,
            None => self.tail = prev,
        }
        let entry = &mut self.entries[index as usize];
        entry.prev = None;
        entry.next = None;
    }

    fn move_to_front(&mut self, index: u32) {
        if self.head == Some(index) {
            return;
        }
        self.detach(index);
        self.attach_front(index);
    }

    fn evict_tail(&mut self) {
        let Some(tail) = self.tail else {
            return;
        };
        self.detach(tail);
        let key = std::mem::take(&mut self.entries[tail as usize].key);
        self.entries[tail as usize].value = Vec::new();
        self.map.remove(&key);
        self.free.push(tail);
    }
}

impl Default for HighlightCache {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::{HighlightCache, HighlightCacheStats};

    fn spans(value: u32) -> Vec<crate::ir::HighlightSpan> {
        vec![crate::ir::HighlightSpan {
            start: value,
            end: value + 1,
            kind: crate::ir::HighlightKind::Keyword,
        }]
    }

    fn key(language: &str, hash: u64) -> (String, u64) {
        (language.to_string(), hash)
    }

    #[test]
    fn default_stats_are_zero() {
        let stats = HighlightCacheStats::default();
        assert_eq!(stats.lookups(), 0);
        assert_eq!(stats.hit_rate(), 0.0);
    }

    #[test]
    fn stats_report_rate() {
        let stats = HighlightCacheStats { hits: 9, misses: 1 };
        assert_eq!(stats.lookups(), 10);
        assert!((stats.hit_rate() - 0.9).abs() < f64::EPSILON);
    }

    #[test]
    fn get_records_hits_and_misses() {
        let mut cache = HighlightCache::new(4);
        assert!(cache.get(&key("rust", 1)).is_none());
        cache.insert(key("rust", 1), spans(0));
        assert!(cache.get(&key("rust", 1)).is_some());
        assert_eq!(cache.stats(), HighlightCacheStats { hits: 1, misses: 1 });
        cache.reset_stats();
        assert_eq!(cache.stats(), HighlightCacheStats::default());
    }

    #[test]
    fn keys_are_namespaced_by_language() {
        let mut cache = HighlightCache::new(4);
        cache.insert(key("rust", 7), spans(1));
        assert!(cache.get(&key("python", 7)).is_none());
        assert!(cache.get(&key("rust", 7)).is_some());
    }

    #[test]
    fn capacity_is_clamped_and_reported() {
        let cache = HighlightCache::new(0);
        assert_eq!(cache.capacity(), 1);
        let cache = HighlightCache::new(8);
        assert_eq!(cache.capacity(), 8);
    }

    #[test]
    fn evicts_least_recently_used() {
        let mut cache = HighlightCache::new(2);
        cache.insert(key("a", 1), spans(1));
        cache.insert(key("b", 2), spans(2));
        // Touch "a" so that "b" becomes the least recently used entry.
        assert!(cache.get(&key("a", 1)).is_some());
        cache.insert(key("c", 3), spans(3));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key("a", 1)).is_some());
        assert!(cache.get(&key("b", 2)).is_none());
        assert!(cache.get(&key("c", 3)).is_some());
    }

    #[test]
    fn reinsert_keeps_single_entry_and_updates_value() {
        let mut cache = HighlightCache::new(4);
        cache.insert(key("a", 1), spans(1));
        cache.insert(key("a", 1), spans(9));
        assert_eq!(cache.len(), 1);
        let value = cache.get(&key("a", 1)).expect("cached");
        assert_eq!(value[0].start, 9);
    }

    #[test]
    fn inserts_after_eviction_reuse_free_slots() {
        let mut cache = HighlightCache::new(1);
        cache.insert(key("a", 1), spans(1));
        cache.insert(key("b", 2), spans(2));
        cache.insert(key("c", 3), spans(3));
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&key("c", 3)).is_some());
    }

    #[test]
    fn default_capacity_is_256() {
        let cache = HighlightCache::default();
        assert_eq!(cache.capacity(), super::DEFAULT_CAPACITY);
    }
}
