//! Pairing store: the pending Host prompt and the last terminal result.
//!
//! The store performs no I/O. The controller starts the attempt on the backend
//! and applies the prompt, decision deadline and terminal outcome here, so
//! every shell renders the same attempt without re-deriving state.

use crate::app_state::snapshot::{AppPairingOutcome, AppPairingPrompt, PairingSnapshot};

/// Pairing section owned by the shell store.
#[derive(Default)]
pub(crate) struct PairingStore {
    snapshot: PairingSnapshot,
}

impl PairingStore {
    pub(crate) fn snapshot(&self) -> PairingSnapshot {
        self.snapshot.clone()
    }

    /// Start a fresh attempt, clearing the previous terminal result.
    pub(crate) fn begin(&mut self) {
        self.snapshot = PairingSnapshot {
            loading: true,
            prompt: None,
            outcome: None,
        };
    }

    /// Publish the confirmed prompt and its decision deadline.
    pub(crate) fn prompt(&mut self, prompt: AppPairingPrompt) {
        self.snapshot.loading = true;
        self.snapshot.prompt = Some(prompt);
    }

    /// Apply the terminal result of the attempt.
    pub(crate) fn finish(&mut self, outcome: AppPairingOutcome) {
        self.snapshot = PairingSnapshot {
            loading: false,
            prompt: None,
            outcome: Some(outcome),
        };
    }

    /// Clear attempt state after the local identity was forgotten.
    pub(crate) fn reset(&mut self) {
        self.snapshot = PairingSnapshot::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prompt() -> AppPairingPrompt {
        AppPairingPrompt {
            host_id: "host-1".to_owned(),
            access_url: "https://access.test".to_owned(),
            fingerprint: "ab".repeat(32),
            fingerprint_display: "AB".to_owned(),
            display_name: "Studio Mac".to_owned(),
            os_family: "macOS".to_owned(),
            expires_at_unix_ms: 1_200,
        }
    }

    #[test]
    fn attempt_lifecycle_projects_one_prompt_then_one_terminal_result() {
        let mut store = PairingStore::default();
        assert_eq!(store.snapshot(), PairingSnapshot::default());

        store.begin();
        let snapshot = store.snapshot();
        assert!(snapshot.loading);
        assert!(snapshot.prompt.is_none());
        assert!(snapshot.outcome.is_none());

        store.prompt(prompt());
        let snapshot = store.snapshot();
        assert!(snapshot.loading);
        assert_eq!(snapshot.prompt.as_ref().expect("prompt").host_id, "host-1");
        assert_eq!(
            snapshot.prompt.as_ref().expect("prompt").expires_at_unix_ms,
            1_200
        );

        store.finish(AppPairingOutcome {
            host_id: Some("host-1".to_owned()),
            code: None,
        });
        let snapshot = store.snapshot();
        assert!(!snapshot.loading);
        assert!(snapshot.prompt.is_none());
        assert_eq!(
            snapshot.outcome.expect("outcome").host_id.as_deref(),
            Some("host-1")
        );

        store.reset();
        assert_eq!(store.snapshot(), PairingSnapshot::default());
    }
}
