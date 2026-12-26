//! Dedicated bounded best-effort live lane for one WebSocket connection.
//!
//! WIRE's live delivery class is best effort: a preview never waits for an
//! acknowledgement, never enters the control outbox and is dropped oldest-first
//! when a connection cannot keep up (WIRE "Live delivery class": "Control
//! messages are never queued behind a live preview", and the Host "drops the
//! oldest pending preview or coalesces text and never blocks or displaces a
//! control or query message").
//!
//! Control frames (`Outbound::Event` and `Outbound::SessionAlert`) therefore
//! travel on their own FIFO, so preview pressure can never fill that queue,
//! trigger its overflow reconnect or delay a session alert. The two lanes meet
//! only in the connection writer, which always drains control first.

use std::collections::VecDeque;
use std::sync::Mutex;

use tokio::sync::Notify;

use super::Outbound;

/// Default number of pending previews retained for one connection.
///
/// A preview is one frame-sized encrypted envelope, so the lane also bounds
/// memory: a slow socket keeps at most this many pending previews, sending the
/// newest frames and dropping the oldest. Text deltas are already coalesced in
/// the watch layer (`LiveDeltaCoalescer`, 40 ms window) before they reach this
/// lane, so the bound fits a few seconds of streaming rather than one frame per
/// token.
pub(crate) const LIVE_OUTBOUND_CAPACITY: usize = 64;

/// Bounded FIFO of best-effort live previews shared by producers and the
/// connection writer.
///
/// Producers never block. When the lane is full the oldest pending preview is
/// dropped to make room for the newest one. `wait_for_item` is cancel safe and
/// re-checks the queue before waiting so a wakeup that races with another
/// ready writer branch cannot lose the last preview.
pub(crate) struct LiveLane {
    queue: Mutex<VecDeque<Outbound>>,
    capacity: usize,
    wake: Notify,
    #[cfg(test)]
    dropped: std::sync::atomic::AtomicU64,
}

impl LiveLane {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
            wake: Notify::new(),
            #[cfg(test)]
            dropped: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Queue one preview without blocking.
    ///
    /// Returns `true` when the lane was full and its oldest pending preview was
    /// dropped to make room for this one.
    pub(crate) fn push(&self, outbound: Outbound) -> bool {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dropped = if queue.len() >= self.capacity {
            queue.pop_front();
            #[cfg(test)]
            self.dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            true
        } else {
            false
        };
        queue.push_back(outbound);
        drop(queue);
        self.wake.notify_one();
        dropped
    }

    /// Take the oldest pending preview, if any.
    pub(crate) fn pop(&self) -> Option<Outbound> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
    }

    /// Resolve when the lane has at least one pending preview.
    ///
    /// The queue is checked after the notification future is created and before
    /// it is awaited, so a push racing with the caller cannot be lost.
    pub(crate) async fn wait_for_item(&self) {
        let notified = self.wake.notified();
        if !self.is_empty() {
            return;
        }
        notified.await;
    }

    fn is_empty(&self) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn preview(device: &str) -> Outbound {
        Outbound::Live {
            device_id: device.to_owned(),
            envelope: Default::default(),
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            preview: None,
        }
    }

    #[test]
    fn a_full_lane_drops_the_oldest_preview() {
        let lane = LiveLane::new(2);
        assert!(!lane.push(preview("device-1")));
        assert!(!lane.push(preview("device-2")));
        assert!(
            lane.push(preview("device-3")),
            "the oldest preview is evicted"
        );
        assert_eq!(lane.len(), 2);
        assert_eq!(lane.dropped(), 1);
        assert!(
            matches!(lane.pop(), Some(Outbound::Live { device_id, .. }) if device_id == "device-2")
        );
        assert!(
            matches!(lane.pop(), Some(Outbound::Live { device_id, .. }) if device_id == "device-3")
        );
        assert!(lane.pop().is_none());
    }

    #[test]
    fn a_preview_burst_stays_bounded_in_memory() {
        let lane = LiveLane::new(LIVE_OUTBOUND_CAPACITY);
        let total = 10_000u64;
        for index in 0..total {
            lane.push(preview(&format!("device-{index}")));
        }
        assert_eq!(lane.len(), LIVE_OUTBOUND_CAPACITY);
        assert_eq!(lane.dropped(), total - LIVE_OUTBOUND_CAPACITY as u64);
        let first = lane.pop().expect("oldest retained preview");
        assert!(
            matches!(first, Outbound::Live { device_id, .. } if device_id == format!("device-{}", total - LIVE_OUTBOUND_CAPACITY as u64)),
            "the newest capacity-sized window is retained"
        );
    }

    #[tokio::test]
    async fn waiting_for_an_item_observes_a_concurrent_push() {
        let lane = Arc::new(LiveLane::new(4));
        let waiter = Arc::clone(&lane);
        let task = tokio::spawn(async move {
            waiter.wait_for_item().await;
            waiter.pop().map(|outbound| match outbound {
                Outbound::Live { device_id, .. } => device_id,
                _ => panic!("live lane holds only previews"),
            })
        });
        // Give the waiter a chance to park before pushing.
        tokio::task::yield_now().await;
        lane.push(preview("device-1"));
        let observed = tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("the push must wake the waiter")
            .unwrap();
        assert_eq!(observed.as_deref(), Some("device-1"));
    }
}
