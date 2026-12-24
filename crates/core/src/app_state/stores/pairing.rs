//! Pairing store: the pending Host prompt and the last terminal result.
//!
//! The store performs no I/O. The controller starts the attempt on the backend
//! and applies the prompt, decision deadline and terminal outcome here, so
//! every shell renders the same attempt without re-deriving state.

use crate::app_state::snapshot::{AppPairingOutcome, AppPairingPrompt, PairingSnapshot};

#[derive(Default)]
enum PairingState {
    #[default]
    Idle,
    Starting,
    Prompting(AppPairingPrompt),
    Finished(AppPairingOutcome),
}

/// Pairing section owned by the shell store.
#[derive(Default)]
pub(crate) struct PairingStore {
    state: PairingState,
}

impl PairingStore {
    pub(crate) fn snapshot(&self) -> PairingSnapshot {
        match &self.state {
            PairingState::Idle => PairingSnapshot::default(),
            PairingState::Starting => PairingSnapshot {
                loading: true,
                prompt: None,
                outcome: None,
            },
            PairingState::Prompting(prompt) => PairingSnapshot {
                loading: true,
                prompt: Some(prompt.clone()),
                outcome: None,
            },
            PairingState::Finished(outcome) => PairingSnapshot {
                loading: false,
                prompt: None,
                outcome: Some(outcome.clone()),
            },
        }
    }

    /// Start a fresh attempt, clearing the previous terminal result.
    pub(crate) fn begin(&mut self) {
        self.state = PairingState::Starting;
    }

    /// Publish the confirmed prompt and its decision deadline.
    pub(crate) fn prompt(&mut self, prompt: AppPairingPrompt) {
        self.state = PairingState::Prompting(prompt);
    }

    /// Apply the terminal result of the attempt.
    pub(crate) fn finish(&mut self, outcome: AppPairingOutcome) {
        self.state = PairingState::Finished(outcome);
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
            failure: None,
        });
        let snapshot = store.snapshot();
        assert!(!snapshot.loading);
        assert!(snapshot.prompt.is_none());
        assert_eq!(
            snapshot.outcome.expect("outcome").host_id.as_deref(),
            Some("host-1")
        );
    }

    #[test]
    fn terminal_failure_projects_the_typed_classification() {
        use crate::app_state::snapshot::PairingFailure;

        let mut store = PairingStore::default();
        store.begin();
        store.finish(AppPairingOutcome {
            host_id: None,
            code: Some(PairingFailure::Timeout.as_str().to_owned()),
            failure: Some(PairingFailure::Timeout),
        });
        let snapshot = store.snapshot();
        assert!(!snapshot.loading);
        assert!(snapshot.prompt.is_none());
        let outcome = snapshot.outcome.expect("outcome");
        assert!(outcome.host_id.is_none());
        assert_eq!(outcome.code.as_deref(), Some("timeout"));
        assert_eq!(outcome.failure, Some(PairingFailure::Timeout));
    }
}
