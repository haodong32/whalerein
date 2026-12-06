use super::{HostResult, HostRouter, OnlineStatus};

#[derive(Default)]
pub(super) struct ReplyDrop {
    command: Option<String>,
    dropped: usize,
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

    pub(in crate::transport) fn fixture_suppress_reply(&self, result: &HostResult) -> bool {
        if result.status != OnlineStatus::Succeeded as i32 || result.command_id.is_empty() {
            return false;
        }
        let mut drop = self.fixture_reply_drop.lock().unwrap();
        if drop.command.as_deref() != Some(&result.command_id) {
            return false;
        }
        drop.command.take();
        drop.dropped += 1;
        true
    }
}
