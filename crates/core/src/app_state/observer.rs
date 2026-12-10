//! Observation of controller state.
//!
//! Two channels are exposed: store-scoped immutable [`StoreSnapshot`] values
//! for structural changes and [`LiveDelta`] values for token output. Platform
//! shells implement [`AppObserver`]; the CLI consumes the same events through a
//! Tokio broadcast channel.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::app_state::delta::LiveDelta;
use crate::app_state::snapshot::StoreSnapshot;

/// One observer event.
///
/// Snapshots are intentionally carried inline: boxing would change the FFI
/// lowering for every snapshot variant.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "channel", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppEvent {
    /// A structural store update.
    Snapshot(StoreSnapshot),
    /// A high-frequency delta.
    Delta(LiveDelta),
}

/// Platform callback receiving controller events.
///
/// Implementations must be cheap and non-blocking: they run on the controller's
/// dispatch task. A shell usually forwards to its main actor.
pub trait AppObserver: Send + Sync + 'static {
    fn on_event(&self, event: AppEvent);
}

impl<F> AppObserver for F
where
    F: Fn(AppEvent) + Send + Sync + 'static,
{
    fn on_event(&self, event: AppEvent) {
        self(event);
    }
}

/// Handle identifying one registered observer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SubscriptionHandle {
    pub id: u64,
}

impl SubscriptionHandle {
    pub(crate) fn next(counter: &AtomicU64) -> Self {
        Self {
            id: counter.fetch_add(1, Ordering::Relaxed) + 1,
        }
    }
}

/// Broadcast channel used by Rust consumers (CLI, tests, future services).
pub type AppEventReceiver = broadcast::Receiver<AppEvent>;

/// Fan-out to registered observers plus the broadcast subscribers.
pub(crate) struct ObserverHub {
    observers: std::sync::Mutex<Vec<(u64, Arc<dyn AppObserver>)>>,
    next_id: AtomicU64,
    sender: broadcast::Sender<AppEvent>,
}

impl ObserverHub {
    pub(crate) fn new() -> Self {
        let (sender, _) = broadcast::channel(1024);
        Self {
            observers: std::sync::Mutex::new(Vec::new()),
            next_id: AtomicU64::new(0),
            sender,
        }
    }

    pub(crate) fn subscribe(&self) -> AppEventReceiver {
        self.sender.subscribe()
    }

    pub(crate) fn register(&self, observer: Arc<dyn AppObserver>) -> SubscriptionHandle {
        let handle = SubscriptionHandle::next(&self.next_id);
        let mut observers = self.observers.lock().expect("observer lock");
        observers.push((handle.id, observer));
        handle
    }

    pub(crate) fn unregister(&self, handle: SubscriptionHandle) -> bool {
        let mut observers = self.observers.lock().expect("observer lock");
        let before = observers.len();
        observers.retain(|(id, _)| *id != handle.id);
        before != observers.len()
    }

    pub(crate) fn publish(&self, events: &[AppEvent]) {
        if events.is_empty() {
            return;
        }
        let observers = {
            let guard = self.observers.lock().expect("observer lock");
            guard
                .iter()
                .map(|(_, observer)| Arc::clone(observer))
                .collect::<Vec<_>>()
        };
        for event in events {
            // A missing receiver is not an error: no Rust subscriber is
            // attached in the common mobile case.
            let _ = self.sender.send(event.clone());
            for observer in &observers {
                observer.on_event(event.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn shell_snapshot(revision: u64) -> StoreSnapshot {
        StoreSnapshot::Shell(crate::app_state::snapshot::ShellSnapshot {
            revision,
            auth: crate::app_state::snapshot::AuthState::SignedOut,
            hosts: Vec::new(),
            active_host: None,
            loading: false,
            error: None,
            recovery: Vec::new(),
            ..crate::app_state::snapshot::ShellSnapshot::default()
        })
    }

    #[test]
    fn observers_receive_events_and_can_unsubscribe() {
        let hub = ObserverHub::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let handle = hub.register(Arc::new(move |event: AppEvent| {
            sink.lock().expect("seen").push(event);
        }));
        hub.publish(&[AppEvent::Snapshot(shell_snapshot(1))]);
        assert_eq!(seen.lock().expect("seen").len(), 1);
        assert!(hub.unregister(handle));
        assert!(!hub.unregister(handle));
        hub.publish(&[AppEvent::Snapshot(shell_snapshot(2))]);
        assert_eq!(seen.lock().expect("seen").len(), 1);
    }

    #[test]
    fn broadcast_subscribers_receive_the_same_events() {
        let hub = ObserverHub::new();
        let mut receiver = hub.subscribe();
        hub.publish(&[AppEvent::Snapshot(shell_snapshot(3))]);
        let event = receiver.try_recv().expect("event");
        assert_eq!(event, AppEvent::Snapshot(shell_snapshot(3)));
    }

    #[test]
    fn publishing_nothing_is_a_no_op() {
        let hub = ObserverHub::new();
        let mut receiver = hub.subscribe();
        hub.publish(&[]);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn handles_are_unique_and_monotonic() {
        let counter = AtomicU64::new(0);
        assert_eq!(SubscriptionHandle::next(&counter).id, 1);
        assert_eq!(SubscriptionHandle::next(&counter).id, 2);
    }
}
