//! Framing and request correlation shared by the local JSON-RPC adapters.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::Hash;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};
use tokio::sync::oneshot;

pub struct RequestIds(AtomicU64);

impl Default for RequestIds {
    fn default() -> Self {
        Self(AtomicU64::new(1))
    }
}

impl RequestIds {
    pub fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RegisterError {
    Closed,
    Busy,
}

pub struct PendingRequests<K, V> {
    state: Mutex<PendingState<K, V>>,
    limit: usize,
}

struct PendingState<K, V> {
    senders: HashMap<K, Option<oneshot::Sender<V>>>,
    closed: bool,
}

impl<K: Hash + Eq + Clone, V> PendingRequests<K, V> {
    pub fn new(limit: usize) -> Self {
        Self {
            state: Mutex::new(PendingState {
                senders: HashMap::new(),
                closed: false,
            }),
            limit,
        }
    }

    fn state(&self) -> MutexGuard<'_, PendingState<K, V>> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn register(
        &self,
        id: K,
    ) -> Result<(RequestGuard<'_, K, V>, oneshot::Receiver<V>), RegisterError> {
        let mut state = self.state();
        if state.closed {
            return Err(RegisterError::Closed);
        }
        if state.senders.len() >= self.limit {
            return Err(RegisterError::Busy);
        }
        let Entry::Vacant(entry) = state.senders.entry(id.clone()) else {
            return Err(RegisterError::Busy);
        };
        let (sender, receiver) = oneshot::channel();
        entry.insert(Some(sender));
        Ok((RequestGuard { requests: self, id }, receiver))
    }

    pub fn complete(&self, id: &K, response: V) {
        let sender = self.state().senders.get_mut(id).and_then(Option::take);
        if let Some(sender) = sender {
            let _ = sender.send(response);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.state().senders.is_empty()
    }

    pub fn close(&self) {
        let senders = {
            let mut state = self.state();
            state.closed = true;
            std::mem::take(&mut state.senders)
        };
        drop(senders);
    }
}

/// Unregisters the request on completion, timeout or caller cancellation.
pub struct RequestGuard<'a, K: Hash + Eq + Clone, V> {
    requests: &'a PendingRequests<K, V>,
    id: K,
}

impl<K: Hash + Eq + Clone, V> Drop for RequestGuard<'_, K, V> {
    fn drop(&mut self) {
        self.requests.state().senders.remove(&self.id);
    }
}

#[derive(Debug)]
pub enum FrameError {
    Io(io::Error),
    TooLarge,
}

/// Read through the first newline or EOF with a bound that includes the newline.
pub async fn read_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    limit: usize,
) -> Result<Option<Vec<u8>>, FrameError> {
    let mut bytes = Vec::new();
    let count = reader
        .take(limit.saturating_add(1) as u64)
        .read_until(b'\n', &mut bytes)
        .await
        .map_err(FrameError::Io)?;
    if count > limit {
        return Err(FrameError::TooLarge);
    }
    Ok((count > 0).then_some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_responses_and_releases_cancelled_slots() {
        let ids = RequestIds::default();
        let requests = PendingRequests::new(1);
        let id = ids.next();
        let (guard, mut reply) = requests.register(id).unwrap();
        assert_eq!(
            requests.register(ids.next()).err(),
            Some(RegisterError::Busy)
        );
        requests.complete(&id, "reply");
        assert_eq!(reply.try_recv(), Ok("reply"));
        drop(guard);

        let (guard, mut reply) = requests.register(ids.next()).unwrap();
        drop(guard);
        assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        let (_guard, mut reply) = requests.register(ids.next()).unwrap();
        requests.close();
        assert_eq!(reply.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        assert_eq!(
            requests.register(ids.next()).err(),
            Some(RegisterError::Closed)
        );
    }

    #[test]
    fn completes_out_of_order_and_ignores_unknown_or_duplicate_responses() {
        let requests = PendingRequests::new(4);
        let (first_guard, mut first) = requests.register(1u64).unwrap();
        let (second_guard, mut second) = requests.register(2u64).unwrap();

        // A later response may arrive first; the earlier request stays pending.
        requests.complete(&2, "second");
        requests.complete(&99, "unknown");
        requests.complete(&2, "duplicate");
        assert_eq!(second.try_recv(), Ok("second"));
        assert_eq!(
            first.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        );

        requests.complete(&1, "first");
        assert_eq!(first.try_recv(), Ok("first"));
        drop((first_guard, second_guard));
        assert!(requests.is_empty());
    }

    #[test]
    fn a_completed_request_keeps_its_slot_until_the_guard_drops() {
        let requests = PendingRequests::new(1);
        let (guard, mut reply) = requests.register(10u64).unwrap();
        requests.complete(&10, "done");
        assert_eq!(
            requests.register(11).err(),
            Some(RegisterError::Busy),
            "a delivered response must not release the slot early"
        );
        // A duplicate completion after the first one is ignored, even while the
        // response is still buffered for the caller.
        requests.complete(&10, "again");
        drop(guard);
        assert_eq!(reply.try_recv(), Ok("done"));
        let (next_guard, mut next) = requests.register(11).unwrap();
        requests.complete(&11, "next");
        assert_eq!(next.try_recv(), Ok("next"));
        drop(next_guard);
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn retains_line_boundaries_and_accepts_exact_limits() {
        let mut bytes = &b"{}\n[]\n"[..];
        assert_eq!(
            read_line(&mut bytes, 3).await.unwrap().as_deref(),
            Some(&b"{}\n"[..])
        );
        assert_eq!(
            read_line(&mut bytes, 3).await.unwrap().as_deref(),
            Some(&b"[]\n"[..])
        );
        assert!(read_line(&mut bytes, 3).await.unwrap().is_none());
        let mut over = &b"{}\n"[..];
        assert!(matches!(
            read_line(&mut over, 2).await,
            Err(FrameError::TooLarge)
        ));
    }
}
