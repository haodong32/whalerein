use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

use super::{HostResult, HostRouter, OnlineStatus};

#[derive(Default)]
pub(super) struct ReplyDrop {
    command: Option<String>,
    dropped: usize,
    drop_pair_commit: bool,
    pair_commit_dropped: usize,
    hold_pair_commit: Option<Arc<Notify>>,
    pair_commit_held: usize,
}

impl HostRouter {
    /// Suppress one successful notification after dispatch and persistence.
    /// Recovery queries and unrelated commands still take the normal path.
    pub fn fixture_drop_command_reply(&self, command: String) {
        self.fixture_reply_drop.lock().unwrap().command = Some(command);
    }

    pub fn fixture_dropped_command_replies(&self) -> usize {
        self.fixture_reply_drop.lock().unwrap().dropped
    }

    pub fn fixture_set_pair_commit_reply_drop(&self, enabled: bool) {
        self.fixture_reply_drop.lock().unwrap().drop_pair_commit = enabled;
    }

    pub fn fixture_dropped_pair_commit_replies(&self) -> usize {
        self.fixture_reply_drop.lock().unwrap().pair_commit_dropped
    }

    pub fn fixture_set_pair_commit_reply_hold(&self, enabled: bool) {
        let mut state = self.fixture_reply_drop.lock().unwrap();
        if enabled {
            state
                .hold_pair_commit
                .get_or_insert_with(|| Arc::new(Notify::new()));
        } else if let Some(gate) = state.hold_pair_commit.take() {
            gate.notify_waiters();
        }
    }

    /// Count successful commit replies that entered the current fixture.
    pub fn fixture_held_pair_commit_replies(&self) -> usize {
        self.fixture_reply_drop.lock().unwrap().pair_commit_held
    }

    /// Hold after Host commitment so Access can time out its transient waiter
    /// and still process the actual late result when the fixture releases it.
    pub(in crate::transport) async fn fixture_hold_pair_commit_reply(&self, result: &HostResult) {
        if result.status != OnlineStatus::Succeeded as i32
            || !result.request_id.starts_with("pair-commit-")
        {
            return;
        }
        let pending = {
            let mut state = self.fixture_reply_drop.lock().unwrap();
            let Some(gate) = state.hold_pair_commit.clone() else {
                return;
            };
            state.pair_commit_held += 1;
            gate.notified_owned()
        };
        let _ = tokio::time::timeout(Duration::from_secs(60), pending).await;
    }

    pub(in crate::transport) fn fixture_suppress_reply(&self, result: &HostResult) -> bool {
        if result.status != OnlineStatus::Succeeded as i32 {
            return false;
        }
        let mut drop = self.fixture_reply_drop.lock().unwrap();
        // Pair commit replies have a request identity but no command ID.
        // Drop every retry until the test stops the original pairing client.
        if drop.drop_pair_commit && result.request_id.starts_with("pair-commit-") {
            drop.pair_commit_dropped += 1;
            return true;
        }
        if result.command_id.is_empty() || drop.command.as_deref() != Some(&result.command_id) {
            return false;
        }
        drop.command.take();
        drop.dropped += 1;
        true
    }
}
