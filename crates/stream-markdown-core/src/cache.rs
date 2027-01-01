//! Bounded `(language, code hash)` highlight cache.
//!
//! A classic intrusive doubly linked list over a slab keeps every operation
//! O(1) without extra dependencies: `get` moves an entry to the front, `insert`
//! appends at the front and evicts the tail once the entry capacity or the byte
//! budget is exceeded. The byte budget is the real memory bound: one dense
//! 32 KB code block can cache ~32k spans (~384 KiB), so an entry-count-only
//! LRU could pin ~100 MiB of spans for the app lifetime in the host's
//! process-wide cache.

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

/// Default byte budget for cached highlight spans: 16 MiB, matching the math
/// raster cache so both process-wide caches share one memory bound.
///
/// Accounting per live entry covers the exact span buffer payload
/// (`Vec::capacity()` × `size_of::<HighlightSpan>()`), both key strings (the
/// `Entry` and the map each own a copy, counted as `2 × language.len()`) and
/// fixed `Entry` + map-slot metadata. Allocator slack and hash-table control
/// bytes are not counted, so this is a slight under-estimate of true RSS while
/// tracking the dominant span payload exactly. A single entry larger than the
/// whole budget is still cached (never evicted by its own insert) until newer
/// data needs room.
pub(crate) const DEFAULT_MAX_BYTES: usize = 16 * 1024 * 1024;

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
    max_bytes: usize,
    bytes: usize,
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
        Self::with_budget(capacity, DEFAULT_MAX_BYTES)
    }

    /// Create a cache with explicit entry and byte budgets. The byte budget is
    /// enforced before the entry cap; a budget of 0 keeps only the newest
    /// single entry.
    pub(crate) fn with_budget(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            max_bytes,
            bytes: 0,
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

    /// Bytes currently accounted for live entries.
    #[cfg(test)]
    pub(crate) fn accounted_bytes(&self) -> usize {
        self.bytes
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
            let entry = &mut self.entries[index as usize];
            let old = entry_bytes(&entry.key, &entry.value);
            let new = entry_bytes(&entry.key, &value);
            self.bytes = self.bytes.saturating_sub(old).saturating_add(new);
            entry.value = value;
            self.move_to_front(index);
            self.evict_to_budget(Some(index));
            return;
        }
        let incoming = entry_bytes(&key, &value);
        // Make room before the new entry joins the map, so the accounting never
        // overflows and the just-inserted entry is never its own eviction
        // candidate. An entry larger than the whole budget is kept alone.
        while !self.map.is_empty()
            && (self.map.len() >= self.capacity
                || self.bytes.saturating_add(incoming) > self.max_bytes)
        {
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
        self.bytes = self.bytes.saturating_add(incoming);
        self.attach_front(index);
    }

    /// Drop least recently used entries until the accounted bytes fit the
    /// budget, never evicting `protected` (the entry just refreshed or
    /// inserted; it may alone exceed the budget).
    fn evict_to_budget(&mut self, protected: Option<u32>) {
        while self.bytes > self.max_bytes && !self.map.is_empty() {
            if protected.is_some_and(|index| self.map.len() == 1 && self.head == Some(index)) {
                break;
            }
            let Some(tail) = self.tail else {
                break;
            };
            if protected == Some(tail) {
                // The protected entry is the only live entry (or the LRU tail
                // with nothing else to drop); stop rather than evict it.
                break;
            }
            self.evict_tail();
        }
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
        let entry = &mut self.entries[tail as usize];
        let key = std::mem::take(&mut entry.key);
        let bytes = entry_bytes(&key, &entry.value);
        entry.value = Vec::new();
        self.bytes = self.bytes.saturating_sub(bytes);
        self.map.remove(&key);
        self.free.push(tail);
    }
}

/// Accounted bytes for one live entry: span buffer capacity, both key strings
/// and fixed `Entry` / map-slot metadata. See [`DEFAULT_MAX_BYTES`].
fn entry_bytes(key: &(String, u64), value: &Vec<HighlightSpan>) -> usize {
    value
        .capacity()
        .saturating_mul(std::mem::size_of::<HighlightSpan>())
        .saturating_add(key.0.len().saturating_mul(2))
        .saturating_add(std::mem::size_of::<Entry>())
        .saturating_add(std::mem::size_of::<((String, u64), u32)>())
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

    // The process-wide highlight cache is shared by every session in the host
    // process. A 32 KB dense code block produces ~32k spans (12 bytes each,
    // ~384 KiB); the entry-count-only LRU held 256 of them (~100 MiB) for the
    // app lifetime. These tests pin the byte budget and its LRU eviction
    // without relying on wall time or RSS measurements.
    const TEST_BUDGET: usize = 16 * 1024 * 1024;
    const SPAN_BYTES: usize = std::mem::size_of::<crate::ir::HighlightSpan>();

    /// `count` adjacent spans, like a densely tokenised JSON/code block.
    fn spans_of(value: u32, count: usize) -> Vec<crate::ir::HighlightSpan> {
        let mut spans = Vec::with_capacity(count);
        for index in 0..count {
            let start = value + index as u32;
            spans.push(crate::ir::HighlightSpan {
                start,
                end: start + 1,
                kind: crate::ir::HighlightKind::Keyword,
            });
        }
        spans
    }

    /// Independent recomputation of the bytes the cache keeps live: the span
    /// buffer capacity, both key strings (entry and map, counted by length),
    /// and the fixed `Entry` + map-slot metadata. Mirrors the accounting
    /// contract documented on `DEFAULT_MAX_BYTES`.
    fn retained_bytes(cache: &HighlightCache) -> usize {
        cache
            .entries
            .iter()
            .filter(|entry| !entry.value.is_empty())
            .map(|entry| {
                entry.value.capacity() * SPAN_BYTES
                    + 2 * entry.key.0.len()
                    + std::mem::size_of::<super::Entry>()
                    + std::mem::size_of::<((String, u64), u32)>()
            })
            .sum()
    }

    #[test]
    fn large_entries_are_evicted_to_the_byte_budget() {
        let mut cache = HighlightCache::new(super::DEFAULT_CAPACITY);
        // 80 entries of 32k spans = ~30.7 MiB of span buffers, well under the
        // 256-entry cap but well over the 16 MiB byte budget.
        for hash in 0..80u64 {
            cache.insert(key("json", hash), spans_of(hash as u32, 32_000));
        }
        let retained = retained_bytes(&cache);
        assert!(
            retained <= TEST_BUDGET,
            "highlight cache retained {retained} bytes ({} entries) for 80 x 32k-span inserts; budget is 16 MiB",
            cache.len()
        );
        assert!(
            cache.len() < 80,
            "the byte budget must evict before the 256-entry cap: retained {} entries",
            cache.len()
        );
        // Newest entries stay warm; the oldest were evicted.
        assert!(cache.get(&key("json", 79)).is_some());
        assert!(cache.get(&key("json", 0)).is_none());
        assert_eq!(cache.stats().misses, 1, "only the evicted lookup missed");
    }

    #[test]
    fn byte_budget_eviction_respects_recent_lookups() {
        let mut cache = HighlightCache::new(super::DEFAULT_CAPACITY);
        // 28k spans = 336 KiB each; about 49 entries fit in the 16 MiB budget.
        cache.insert(key("a", 1), spans_of(1, 28_000));
        cache.insert(key("b", 2), spans_of(2, 28_000));
        // Refresh "a" so "b" becomes the least recently used entry.
        assert!(cache.get(&key("a", 1)).is_some());
        // 2 + 48 = 50 entries exceeds the budget by one entry's worth, so
        // exactly the LRU tail ("b") must be evicted.
        for hash in 10..58u64 {
            cache.insert(key("x", hash), spans_of(hash as u32, 28_000));
        }
        assert!(
            cache.get(&key("a", 1)).is_some(),
            "a recently used entry must survive budget eviction"
        );
        assert!(
            cache.get(&key("b", 2)).is_none(),
            "the least recently used entry must be evicted first"
        );
        assert_eq!(
            cache.len(),
            49,
            "one eviction brings the cache under budget"
        );
        let retained = retained_bytes(&cache);
        assert!(
            retained <= TEST_BUDGET,
            "retained {retained} bytes exceeds the 16 MiB budget"
        );
    }

    #[test]
    fn a_single_entry_over_budget_is_kept_alone_until_a_newer_insert_evicts_it() {
        let mut cache = HighlightCache::new(super::DEFAULT_CAPACITY);
        // 1.5M spans = ~17.2 MiB, larger than the whole budget.
        cache.insert(key("json", 1), spans_of(1, 1_500_000));
        assert_eq!(cache.len(), 1);
        assert!(
            retained_bytes(&cache) > TEST_BUDGET,
            "the oversized entry itself is what exceeds the budget"
        );
        assert!(
            cache.get(&key("json", 1)).is_some(),
            "the just-inserted entry is never evicted by its own insert"
        );
        // The next insert cannot fit beside the oversized entry, which is the
        // LRU tail and must be evicted so the small entry fits under budget.
        cache.insert(key("rust", 2), spans(7));
        assert!(
            cache.get(&key("json", 1)).is_none(),
            "the oversized entry must be evicted once newer data needs room"
        );
        assert!(cache.get(&key("rust", 2)).is_some());
        assert_eq!(cache.len(), 1);
        let retained = retained_bytes(&cache);
        assert!(
            retained <= TEST_BUDGET,
            "after evicting the oversized entry, retained {retained} bytes must fit the budget"
        );

        // Replacing an entry with a larger value must not leak its old bytes
        // into the accounting, and repeatedly alternating huge entries must
        // neither underflow nor keep more than one live entry.
        cache.insert(key("json", 3), spans_of(3, 1_500_000));
        cache.insert(key("json", 4), spans_of(4, 2_000_000));
        assert_eq!(cache.len(), 1, "old oversized entry evicted before insert");
        assert!(cache.get(&key("json", 3)).is_none());
        assert!(cache.get(&key("json", 4)).is_some());
        assert!(
            retained_bytes(&cache) > TEST_BUDGET,
            "the single 2M-span entry is retained alone"
        );
    }

    #[test]
    fn accounted_bytes_track_inserts_updates_hits_and_evictions() {
        // 30 KB budget: one 2k-span entry (~24 KB) fits; growing it to 3k spans
        // (~36 KB) only fits alone; a 10-span entry plus a 1k-span entry fit.
        let mut cache = HighlightCache::with_budget(4, 30_000);
        assert_eq!(cache.accounted_bytes(), 0);
        cache.insert(key("rust", 1), spans_of(1, 1_000));
        assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
        cache.insert(key("rust", 1), spans_of(1, 2_000));
        assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
        assert_eq!(cache.len(), 1);
        // A lookup only refreshes recency; it never changes accounting.
        let before = cache.accounted_bytes();
        assert!(cache.get(&key("rust", 1)).is_some());
        assert_eq!(cache.accounted_bytes(), before);
        // A small entry fits beside the 2k-span entry.
        cache.insert(key("json", 2), spans_of(2, 100));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
        // Growing the refreshed entry past the remaining budget evicts the LRU
        // tail (json), and the oversized updated entry is kept alone rather
        // than evicted by its own update.
        cache.insert(key("rust", 1), spans_of(1, 3_000));
        assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&key("json", 2)).is_none());
        assert!(cache.accounted_bytes() > 3_000 * SPAN_BYTES);
        // Shrinking the value returns its bytes to the accounting: a later
        // entry of the freed size fits under the budget again.
        cache.insert(key("rust", 1), spans_of(1, 10));
        assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
        assert!(cache.accounted_bytes() < 1_000);
        cache.insert(key("json", 3), spans_of(3, 1_000));
        assert_eq!(cache.len(), 2, "10 + 1000 spans fit under the 30 KB budget");
        assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
    }

    /// `budget` is an exact multiple of one entry's accounted bytes, so the
    /// boundary between "fits" and "evicts" is deterministic.
    #[test]
    fn byte_budget_evicts_only_when_the_next_entry_crosses_the_limit() {
        let mut probe = HighlightCache::with_budget(256, usize::MAX);
        probe.insert(key("k", 1), spans_of(1, 64));
        let entry = probe.accounted_bytes();
        assert_eq!(entry, retained_bytes(&probe));

        // Exactly two entries fit: the second insert must not evict the first.
        let mut exact = HighlightCache::with_budget(256, 2 * entry);
        exact.insert(key("k", 1), spans_of(1, 64));
        exact.insert(key("k", 2), spans_of(2, 64));
        assert_eq!(exact.len(), 2, "2 x entry fits a 2 x entry budget exactly");
        assert_eq!(exact.accounted_bytes(), 2 * entry);
        assert!(exact.get(&key("k", 1)).is_some());
        assert!(exact.get(&key("k", 2)).is_some());
        // The third pushes the oldest over the limit and evicts exactly one.
        exact.insert(key("k", 3), spans_of(3, 64));
        assert_eq!(exact.len(), 2);
        assert!(exact.get(&key("k", 1)).is_none());
        assert!(exact.get(&key("k", 2)).is_some());
        assert!(exact.get(&key("k", 3)).is_some());
        assert_eq!(exact.accounted_bytes(), 2 * entry);

        // One byte short of two entries: the second insert evicts the first
        // and the retained accounting never exceeds the budget.
        let mut tight = HighlightCache::with_budget(256, 2 * entry - 1);
        tight.insert(key("k", 1), spans_of(1, 64));
        assert_eq!(tight.len(), 1);
        assert_eq!(tight.accounted_bytes(), entry);
        tight.insert(key("k", 2), spans_of(2, 64));
        assert_eq!(tight.len(), 1, "2 x entry does not fit (2 x entry - 1)");
        assert!(tight.get(&key("k", 1)).is_none());
        assert!(tight.get(&key("k", 2)).is_some());
        assert!(tight.accounted_bytes() < 2 * entry);
        assert_eq!(tight.accounted_bytes(), retained_bytes(&tight));
    }

    #[test]
    fn zero_byte_budget_keeps_only_the_latest_entry_and_never_underflows() {
        let mut cache = HighlightCache::with_budget(256, 0);
        for hash in 0..10u64 {
            cache.insert(key("json", hash), spans_of(hash as u32, 64));
            assert_eq!(cache.len(), 1);
            assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
        }
        assert!(cache.get(&key("json", 9)).is_some());
        assert!(cache.get(&key("json", 0)).is_none());
        // Updating the single entry keeps the accounting consistent.
        cache.insert(key("json", 9), spans_of(9, 128));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.accounted_bytes(), retained_bytes(&cache));
        assert!(cache.accounted_bytes() > 0);
    }
}
