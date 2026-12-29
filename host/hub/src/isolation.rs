//! Per-instance concurrency, event buffering and deadlines.
//!
//! Every instance gets its own operation budget, watch budget and inventory
//! refresh slot. Nothing here is global: a stalled read or a saturated event
//! producer on instance A never waits on a mutex that instance B needs, so B's
//! approval and interrupt still complete within their deadlines.
//!
//! Watch forwarding uses a bounded channel. When it overflows, the forwarder
//! emits one scoped [`crate::router::RoutedEvent::Gap`] rather than growing
//! memory or replaying mutations.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{HubError, HubResult};

/// Limits applied per instance.
#[derive(Clone, Debug)]
pub struct IsolationConfig {
    /// Concurrent dispatched operations per instance.
    pub max_operations_per_instance: usize,
    /// Concurrent watches per instance.
    pub max_watches_per_instance: usize,
    /// Buffered routed events per watch before a scoped gap.
    pub event_buffer: usize,
    /// Deadline used when a routed operation carries `deadline_ms = 0`.
    pub default_deadline_ms: u64,
    /// Deadline for one inventory list page.
    pub inventory_timeout_ms: u64,
    /// Maximum pages fetched in one refresh before treating it as partial.
    pub max_inventory_pages: usize,
}

impl Default for IsolationConfig {
    fn default() -> Self {
        Self {
            max_operations_per_instance: 8,
            max_watches_per_instance: 16,
            event_buffer: 64,
            default_deadline_ms: 30_000,
            inventory_timeout_ms: 15_000,
            max_inventory_pages: 64,
        }
    }
}

struct InstanceBudget {
    operations: Arc<Semaphore>,
    watches: AtomicUsize,
}

/// A held operation slot. Released on drop.
pub struct OperationPermit {
    _permit: OwnedSemaphorePermit,
}

impl fmt::Debug for OperationPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OperationPermit").finish_non_exhaustive()
    }
}

/// A held watch slot. Released on drop.
pub struct WatchPermit {
    budget: Arc<InstanceBudget>,
}

impl Drop for WatchPermit {
    fn drop(&mut self) {
        self.budget.watches.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A held inventory refresh slot. Released on drop.
pub struct RefreshPermit {
    isolation: Arc<IsolationInner>,
    instance: String,
}

impl Drop for RefreshPermit {
    fn drop(&mut self) {
        self.isolation
            .refreshing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.instance);
    }
}

struct IsolationInner {
    config: IsolationConfig,
    budgets: Mutex<HashMap<String, Arc<InstanceBudget>>>,
    refreshing: Mutex<HashSet<String>>,
}

/// Isolation scheduler shared by the Hub.
#[derive(Clone)]
pub struct Isolation {
    inner: Arc<IsolationInner>,
}

impl fmt::Debug for Isolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Isolation")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl Isolation {
    pub fn new(config: IsolationConfig) -> Self {
        Self {
            inner: Arc::new(IsolationInner {
                config,
                budgets: Mutex::new(HashMap::new()),
                refreshing: Mutex::new(HashSet::new()),
            }),
        }
    }

    pub fn config(&self) -> &IsolationConfig {
        &self.inner.config
    }

    fn budgets(&self) -> MutexGuard<'_, HashMap<String, Arc<InstanceBudget>>> {
        self.inner
            .budgets
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn budget(&self, instance: &str) -> Arc<InstanceBudget> {
        let mut guard = self.budgets();
        guard
            .entry(instance.to_string())
            .or_insert_with(|| {
                Arc::new(InstanceBudget {
                    operations: Arc::new(Semaphore::new(
                        self.inner.config.max_operations_per_instance.max(1),
                    )),
                    watches: AtomicUsize::new(0),
                })
            })
            .clone()
    }

    /// Reserve one operation slot for an instance.
    pub fn try_begin_operation(&self, instance: &str) -> HubResult<OperationPermit> {
        let budget = self.budget(instance);
        match budget.operations.clone().try_acquire_owned() {
            Ok(permit) => Ok(OperationPermit { _permit: permit }),
            Err(_) => Err(HubError::Busy),
        }
    }

    /// Reserve one watch slot for an instance.
    pub fn begin_watch(&self, instance: &str) -> HubResult<WatchPermit> {
        let budget = self.budget(instance);
        let current = budget.watches.fetch_add(1, Ordering::SeqCst);
        if current >= self.inner.config.max_watches_per_instance.max(1) {
            budget.watches.fetch_sub(1, Ordering::SeqCst);
            return Err(HubError::Busy);
        }
        Ok(WatchPermit { budget })
    }

    /// Reserve the single inventory refresh slot for an instance.
    pub fn try_begin_refresh(&self, instance: &str) -> HubResult<RefreshPermit> {
        let mut refreshing = self
            .inner
            .refreshing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !refreshing.insert(instance.to_string()) {
            return Err(HubError::Busy);
        }
        Ok(RefreshPermit {
            isolation: self.inner.clone(),
            instance: instance.to_string(),
        })
    }

    /// Effective deadline for a routed operation.
    pub fn deadline(&self, requested_ms: u64) -> Duration {
        let ms = if requested_ms == 0 {
            self.inner.config.default_deadline_ms
        } else {
            requested_ms
        };
        Duration::from_millis(ms.max(1))
    }

    /// Deadline for one inventory page.
    pub fn inventory_deadline(&self) -> Duration {
        Duration::from_millis(self.inner.config.inventory_timeout_ms.max(1))
    }

    /// Forget all per-instance state when the authority changes.
    pub fn reset(&self) {
        self.budgets().clear();
        self.inner
            .refreshing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_slots_are_bounded_per_instance() {
        let isolation = Isolation::new(IsolationConfig {
            max_operations_per_instance: 1,
            ..IsolationConfig::default()
        });
        let permit = isolation.try_begin_operation("a").expect("first");
        assert!(matches!(
            isolation.try_begin_operation("a"),
            Err(HubError::Busy)
        ));
        // Another instance is unaffected.
        let other = isolation.try_begin_operation("b").expect("other");
        drop(permit);
        assert!(isolation.try_begin_operation("a").is_ok());
        drop(other);
    }

    #[test]
    fn watch_slots_are_bounded_and_released() {
        let isolation = Isolation::new(IsolationConfig {
            max_watches_per_instance: 1,
            ..IsolationConfig::default()
        });
        let permit = isolation.begin_watch("a").expect("first");
        assert!(matches!(isolation.begin_watch("a"), Err(HubError::Busy)));
        drop(permit);
        assert!(isolation.begin_watch("a").is_ok());
    }

    #[test]
    fn refresh_is_exclusive_per_instance() {
        let isolation = Isolation::new(IsolationConfig::default());
        let permit = isolation.try_begin_refresh("a").expect("first");
        assert!(matches!(
            isolation.try_begin_refresh("a"),
            Err(HubError::Busy)
        ));
        assert!(isolation.try_begin_refresh("b").is_ok());
        drop(permit);
        assert!(isolation.try_begin_refresh("a").is_ok());
    }

    #[test]
    fn deadlines_use_the_default_for_zero() {
        let isolation = Isolation::new(IsolationConfig {
            default_deadline_ms: 1234,
            inventory_timeout_ms: 55,
            ..IsolationConfig::default()
        });
        assert_eq!(isolation.deadline(0), Duration::from_millis(1234));
        assert_eq!(isolation.deadline(7), Duration::from_millis(7));
        assert_eq!(isolation.inventory_deadline(), Duration::from_millis(55));
    }

    #[test]
    fn reset_clears_budgets() {
        let isolation = Isolation::new(IsolationConfig {
            max_operations_per_instance: 1,
            ..IsolationConfig::default()
        });
        let permit = isolation.try_begin_operation("a").expect("first");
        isolation.reset();
        assert!(isolation.try_begin_operation("a").is_ok());
        drop(permit);
    }
}
