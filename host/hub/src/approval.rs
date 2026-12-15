//! In-memory lifecycle bookkeeping for adapter-owned interactive requests.
//!
//! Adapters translate between their native protocol and the Hub, but they all
//! need the same small state machine for requests that wait on a human decision
//! and are later settled by one native write. This module holds that state
//! machine once: a pending map plus the terminal sets that make settlement
//! exclusive and irreversible.
//!
//! Invariants:
//!
//! * One key settles at most once: settlement removes the pending entry before
//!   the caller writes, so a second attempt sees [`SettleError::Settling`] and
//!   a finished one sees [`SettleError::Resolved`] or
//!   [`SettleError::Uncertain`].
//! * A recycled key never settles its replacement: inserting over a pending key
//!   tombstones it, and a tombstoned key is refused before the replacement is
//!   consulted.
//! * A retired or uncertain key never settles. Retirement happens when the
//!   owning adapter or transport is replaced; uncertainty happens when the
//!   native write was attempted but its acknowledgement was lost.
//! * Everything is in memory. A Hub restart drops every pending entry, which
//!   matches the adapter contract: nothing is replayed onto a new connection.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use tokio::sync::Mutex;

/// What one settlement attempt decided while holding the registry lock.
#[derive(Debug, PartialEq, Eq)]
pub enum Step<E> {
    /// Refuse this attempt and keep the stored entry unchanged.
    Reject(E),
    /// Refuse this attempt and retire the stored entry permanently.
    Retire(E),
    /// Accept a partial transition (for example recording one answer of a
    /// batch) and keep the entry pending.
    Keep,
    /// Move the entry to settling and hand it to the caller, who must finish it
    /// with [`Registry::finish`] after writing the native response.
    Settle,
}

/// Why the registry refused to consult the pending entry.
#[derive(Debug, PartialEq, Eq)]
pub enum SettleError<E> {
    /// A recycled key tombstoned this identity.
    Retired,
    /// Another settlement is in flight.
    Settling,
    /// An earlier native write was attempted and its outcome is unknown.
    Uncertain,
    /// The entry already settled successfully.
    Resolved,
    /// The key was never inserted (or was already retired and cleaned up).
    Missing,
    /// The caller's own validation closure refused the attempt.
    Rejected(E),
}

#[derive(Debug)]
struct State<K, V> {
    pending: HashMap<K, V>,
    settling: HashSet<K>,
    resolved: HashSet<K>,
    retired: HashSet<K>,
    uncertain: HashSet<K>,
}

impl<K, V> Default for State<K, V> {
    fn default() -> Self {
        Self {
            pending: HashMap::new(),
            settling: HashSet::new(),
            resolved: HashSet::new(),
            retired: HashSet::new(),
            uncertain: HashSet::new(),
        }
    }
}

/// Generic pending lifecycle shared by adapter approval and question flows.
#[derive(Debug)]
pub struct Registry<K, V> {
    state: Mutex<State<K, V>>,
}

impl<K, V> Default for Registry<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> Registry<K, V> {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State::default()),
        }
    }
}

impl<K, V> Registry<K, V>
where
    K: Eq + Hash + Clone,
{
    /// Insert one pending entry. A different value already pending under the
    /// same key is retired first, so the replacement can never be settled by an
    /// attempt aimed at the old value. Returns whether a previous entry was
    /// retired.
    pub async fn insert(&self, key: K, value: V) -> bool {
        let mut state = self.state.lock().await;
        let replaced = state.pending.remove(&key).is_some();
        if replaced {
            state.retired.insert(key.clone());
        }
        state.settling.remove(&key);
        state.resolved.remove(&key);
        state.uncertain.remove(&key);
        state.pending.insert(key, value);
        replaced
    }

    /// Visit every pending entry's key, in no particular order.
    pub async fn keys(&self) -> Vec<K> {
        let state = self.state.lock().await;
        state.pending.keys().cloned().collect()
    }

    /// Return the key of the first pending entry accepted by `keep`.
    pub async fn key_where<F>(&self, keep: F) -> Option<K>
    where
        F: Fn(&V) -> bool,
    {
        let state = self.state.lock().await;
        state
            .pending
            .iter()
            .find(|(_, value)| keep(value))
            .map(|(key, _)| key.clone())
    }

    /// Retire one pending entry. Returns whether it was pending; settling and
    /// already-terminal entries are left untouched.
    pub async fn retire(&self, key: &K) -> bool {
        let mut state = self.state.lock().await;
        if state.pending.remove(key).is_some() {
            state.retired.insert(key.clone());
            true
        } else {
            false
        }
    }

    /// Retire every pending entry accepted by `predicate`. Entries already
    /// settling are left alone, matching an expiry sweep that only owns open
    /// requests.
    pub async fn retire_matching<F>(&self, predicate: F) -> Vec<K>
    where
        F: Fn(&V) -> bool,
    {
        let mut state = self.state.lock().await;
        let keys: Vec<K> = state
            .pending
            .iter()
            .filter(|(_, value)| predicate(value))
            .map(|(key, _)| key.clone())
            .collect();
        for key in &keys {
            state.pending.remove(key);
            state.retired.insert(key.clone());
        }
        keys
    }

    /// Mark every pending entry accepted by `predicate` resolved externally
    /// (for example a native "resolved" notification).
    pub async fn settle_matching<F>(&self, predicate: F) -> Vec<(K, V)>
    where
        F: Fn(&V) -> bool,
    {
        let mut state = self.state.lock().await;
        let keys: Vec<K> = state
            .pending
            .iter()
            .filter(|(_, value)| predicate(value))
            .map(|(key, _)| key.clone())
            .collect();
        let mut matched = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(value) = state.pending.remove(&key) {
                state.settling.remove(&key);
                state.resolved.insert(key.clone());
                matched.push((key, value));
            }
        }
        matched
    }

    /// Single settlement entry point. The registry checks the terminal sets,
    /// then runs `step` on the pending value while still holding the lock, and
    /// applies the returned transition atomically.
    pub async fn settle<E, F>(&self, key: &K, step: F) -> Result<Option<V>, SettleError<E>>
    where
        F: FnOnce(&mut V) -> Step<E>,
    {
        let mut state = self.state.lock().await;
        if state.retired.contains(key) {
            return Err(SettleError::Retired);
        }
        if state.settling.contains(key) {
            return Err(SettleError::Settling);
        }
        if state.uncertain.contains(key) {
            return Err(SettleError::Uncertain);
        }
        if state.resolved.contains(key) {
            return Err(SettleError::Resolved);
        }
        let Some(entry) = state.pending.get_mut(key) else {
            return Err(SettleError::Missing);
        };
        match step(entry) {
            Step::Reject(error) => Err(SettleError::Rejected(error)),
            Step::Keep => Ok(None),
            Step::Retire(error) => {
                state.pending.remove(key);
                state.retired.insert(key.clone());
                Err(SettleError::Rejected(error))
            }
            Step::Settle => {
                let value = state
                    .pending
                    .remove(key)
                    .expect("pending entry was borrowed above");
                state.settling.insert(key.clone());
                Ok(Some(value))
            }
        }
    }

    /// Complete a settlement started by [`Registry::settle`].
    pub async fn finish(&self, key: &K, written: bool) {
        let mut state = self.state.lock().await;
        state.settling.remove(key);
        if written {
            state.resolved.insert(key.clone());
        } else {
            state.uncertain.insert(key.clone());
        }
    }

    /// Drop every open entry when the transport dies. Settling entries become
    /// retired because their native write can no longer be acknowledged.
    pub async fn retire_all(&self) {
        let mut state = self.state.lock().await;
        let pending: Vec<K> = state.pending.keys().cloned().collect();
        for key in pending {
            state.pending.remove(&key);
            state.retired.insert(key);
        }
        let settling: Vec<K> = state.settling.drain().collect();
        for key in settling {
            state.retired.insert(key);
        }
    }
}

impl<K, V> Registry<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone,
{
    /// Clone every pending value accepted by `keep`.
    pub async fn snapshot<F>(&self, keep: F) -> Vec<V>
    where
        F: Fn(&V) -> bool,
    {
        let state = self.state.lock().await;
        state
            .pending
            .values()
            .filter(|value| keep(value))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(id: u64) -> u64 {
        id
    }

    #[tokio::test]
    async fn insert_over_a_pending_key_retires_it() {
        let registry: Registry<String, u64> = Registry::new();
        assert!(!registry.insert("k".into(), value(1)).await);
        assert!(registry.insert("k".into(), value(2)).await, "replaced");
        assert_eq!(registry.snapshot(|_| true).await, vec![2]);
        let error = registry
            .settle::<(), _>(&"k".into(), |_| Step::Settle)
            .await
            .unwrap_err();
        assert_eq!(error, SettleError::Retired);
    }

    #[tokio::test]
    async fn settlement_is_exclusive() {
        let registry: Registry<String, u64> = Registry::new();
        registry.insert("k".into(), value(1)).await;
        let first = registry
            .settle::<(), _>(&"k".into(), |value| {
                *value += 1;
                Step::Settle
            })
            .await
            .expect("first settlement")
            .expect("settled value");
        assert_eq!(first, 2);
        let second = registry
            .settle::<(), _>(&"k".into(), |_| Step::Settle)
            .await
            .unwrap_err();
        assert_eq!(second, SettleError::Settling);
        registry.finish(&"k".into(), true).await;
        let third = registry
            .settle::<(), _>(&"k".into(), |_| Step::Settle)
            .await
            .unwrap_err();
        assert_eq!(third, SettleError::Resolved);
    }

    #[tokio::test]
    async fn a_lost_ack_makes_the_key_uncertain() {
        let registry: Registry<String, u64> = Registry::new();
        registry.insert("k".into(), value(1)).await;
        registry
            .settle::<(), _>(&"k".into(), |_| Step::Settle)
            .await
            .expect("settlement starts");
        registry.finish(&"k".into(), false).await;
        let error = registry
            .settle::<(), _>(&"k".into(), |_| Step::Settle)
            .await
            .unwrap_err();
        assert_eq!(error, SettleError::Uncertain);
    }

    #[tokio::test]
    async fn external_resolution_blocks_settlement() {
        let registry: Registry<String, u64> = Registry::new();
        registry.insert("a".into(), value(1)).await;
        registry.insert("b".into(), value(1)).await;
        registry.insert("c".into(), value(2)).await;
        let matched = registry.settle_matching(|value| *value == 1).await;
        assert_eq!(matched.len(), 2);
        for key in ["a", "b"] {
            let error = registry
                .settle::<(), _>(&key.into(), |_| Step::Settle)
                .await
                .unwrap_err();
            assert_eq!(error, SettleError::Resolved);
        }
        assert!(registry
            .settle::<(), _>(&"c".into(), |_| Step::Settle)
            .await
            .expect("unmatched key still settles")
            .is_some());
    }

    #[tokio::test]
    async fn retire_all_clears_pending_and_settling() {
        let registry: Registry<String, u64> = Registry::new();
        registry.insert("open".into(), value(1)).await;
        registry.insert("settling".into(), value(2)).await;
        registry
            .settle::<(), _>(&"settling".into(), |_| Step::Settle)
            .await
            .expect("settlement starts");
        registry.retire_all().await;
        assert!(registry.snapshot(|_| true).await.is_empty());
        for key in ["open", "settling"] {
            let error = registry
                .settle::<(), _>(&key.into(), |_| Step::Settle)
                .await
                .unwrap_err();
            assert_eq!(error, SettleError::Retired);
        }
    }

    #[tokio::test]
    async fn reject_keeps_the_entry_pending_and_retire_drops_it() {
        let registry: Registry<String, u64> = Registry::new();
        registry.insert("k".into(), value(1)).await;
        let rejected = registry
            .settle::<&str, _>(&"k".into(), |_| Step::Reject("nope"))
            .await
            .unwrap_err();
        assert_eq!(rejected, SettleError::Rejected("nope"));
        assert_eq!(registry.snapshot(|_| true).await, vec![1]);
        let retired = registry
            .settle::<&str, _>(&"k".into(), |_| Step::Retire("expired"))
            .await
            .unwrap_err();
        assert_eq!(retired, SettleError::Rejected("expired"));
        assert!(registry.snapshot(|_| true).await.is_empty());
        assert_eq!(
            registry
                .settle::<&str, _>(&"k".into(), |_| Step::Settle)
                .await
                .unwrap_err(),
            SettleError::Retired
        );
    }
}
