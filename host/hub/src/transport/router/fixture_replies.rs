use std::sync::Arc;
use tokio::sync::Notify;

use super::HostRouter;

#[derive(Default)]
pub(super) struct ReplyDrop {
    command: Option<String>,
    dropped: usize,
    drop_pair_commit: bool,
    pair_commit_dropped: usize,
    hold_pair_commit: Option<Arc<Notify>>,
    pair_commit_held: usize,
}

impl ReplyDrop {
    /// Consume the pending drop when the finished command matches. The command
    /// still ran and persisted; only its reply is suppressed.
    pub(super) fn take_dropped_command(&mut self, command_id: &str) -> bool {
        if self.command.as_deref() != Some(command_id) {
            return false;
        }
        self.command = None;
        self.dropped += 1;
        true
    }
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
}

#[cfg(test)]
mod tests {
    use super::ReplyDrop;

    #[test]
    fn a_configured_command_reply_drops_exactly_once() {
        let mut state = ReplyDrop {
            command: Some("command-1".into()),
            ..ReplyDrop::default()
        };
        assert!(!state.take_dropped_command("command-2"));
        assert!(state.take_dropped_command("command-1"));
        assert!(!state.take_dropped_command("command-1"));
        assert_eq!(state.dropped, 1);
    }
}
