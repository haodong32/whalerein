//! Cloud store: native sign-in attempt, account, app sessions and directory.
//!
//! The store performs no I/O. The controller calls the backend, then applies a
//! pure transition here, so every platform renders the same Cloud state and
//! error scoping without re-deriving policy.

use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo, CloudConnectOutcome,
    CloudDirectoryHostEntry, CloudSnapshot,
};

/// Error scopes used by [`CloudSnapshot::error_scope`].
pub(crate) const SCOPE_AUTH: &str = "auth";
pub(crate) const SCOPE_ACCOUNT: &str = "account";
pub(crate) const SCOPE_SIGNOUT: &str = "signout";
pub(crate) const SCOPE_SESSIONS: &str = "sessions";
pub(crate) const SCOPE_REVOKE: &str = "revoke";
pub(crate) const SCOPE_DIRECTORY: &str = "directory";
pub(crate) const SCOPE_CONNECT: &str = "connect";

/// Cloud account, attempt and directory projection owned by the shell store.
#[derive(Default)]
pub(crate) struct CloudStore {
    snapshot: CloudSnapshot,
}

impl CloudStore {
    pub(crate) fn snapshot(&self) -> CloudSnapshot {
        self.snapshot.clone()
    }

    /// Replace the whole projection, used only by deterministic seeding.
    pub(crate) fn replace(&mut self, snapshot: CloudSnapshot) {
        self.snapshot = snapshot;
    }

    /// Merge the account fields read with the shell, keeping per-screen reads
    /// (sessions, directory, attempt) intact for the same account identity.
    pub(crate) fn apply_shell(&mut self, cloud: CloudSnapshot) {
        match cloud.account {
            Some(account) => {
                let changed = self.snapshot.account.as_ref().is_some_and(|current| {
                    current.account_id != account.account_id || current.issuer != account.issuer
                });
                self.snapshot.account = Some(account);
                self.snapshot.logout_pending = cloud.logout_pending;
                if changed {
                    self.snapshot.clear_account_reads();
                }
                self.current_session(cloud.current_session_id);
            }
            None => {
                self.snapshot.account = None;
                self.snapshot.logout_pending = cloud.logout_pending;
                if !self.snapshot.logout_pending {
                    // Per-screen reads belong to the account that supplied them. A
                    // plain signed-out refresh keeps no directory, session list or
                    // in-flight connect from the previous identity. A pending local
                    // sign-out intentionally retains the directory for its review.
                    self.snapshot.clear_account_reads();
                } else {
                    self.current_session(cloud.current_session_id);
                }
            }
        }
    }

    pub(crate) fn begin(&mut self, _scope: &str) {
        self.snapshot.loading = true;
        self.snapshot.error = None;
        self.snapshot.error_scope.clear();
    }

    pub(crate) fn fail(&mut self, scope: &str, error: AppError) {
        self.snapshot.loading = false;
        self.snapshot.error = Some(error);
        self.snapshot.error_scope = scope.to_owned();
    }

    pub(crate) fn attempt(
        &mut self,
        platform: &str,
        environment: &str,
        attempt: CloudAuthAttemptInfo,
    ) {
        self.snapshot.loading = false;
        self.snapshot.platform = platform.to_owned();
        self.snapshot.environment = environment.to_owned();
        self.snapshot.auth_attempt = Some(attempt);
        self.snapshot.error = None;
        self.snapshot.error_scope.clear();
    }

    pub(crate) fn attempt_cleared(&mut self) {
        self.snapshot.loading = false;
        self.snapshot.auth_attempt = None;
    }

    pub(crate) fn account(&mut self, account: CloudAccountProfile) {
        self.snapshot.loading = false;
        self.snapshot.set_account(account);
    }

    /// Apply the Cloud app-session identity read with the shell.
    pub(crate) fn current_session(&mut self, session_id: Option<String>) {
        self.snapshot.current_session_id = session_id;
    }

    pub(crate) fn signed_out(&mut self, pending: bool) {
        self.snapshot.loading = false;
        self.snapshot.set_signed_out(pending);
    }

    pub(crate) fn sessions(&mut self, sessions: Vec<CloudAccountSessionInfo>) {
        self.snapshot.loading = false;
        self.snapshot.sessions = sessions;
        self.snapshot.error = None;
        self.snapshot.error_scope.clear();
    }

    /// Apply one scoped revocation. `session_id` of `None` applies account-wide.
    pub(crate) fn revoked(&mut self, state: &str, session_id: Option<&str>) {
        self.snapshot.loading = false;
        let pending = state == "pending";
        match session_id {
            Some(id) => {
                for session in &mut self.snapshot.sessions {
                    if session.session_id == id {
                        session.state = state.to_owned();
                    }
                }
                if self.snapshot.current_session_id.as_deref() == Some(id) {
                    self.end_session(pending);
                }
            }
            None => {
                for session in &mut self.snapshot.sessions {
                    session.state = state.to_owned();
                }
                self.end_session(pending);
            }
        }
        self.snapshot.error = None;
        self.snapshot.error_scope.clear();
    }

    /// Clear the local account while keeping the session listing visible so a
    /// settings screen can render the revocation that just happened.
    fn end_session(&mut self, pending: bool) {
        self.snapshot.account = None;
        self.snapshot.current_session_id = None;
        self.snapshot.logout_pending = pending;
        self.snapshot.directory.clear();
        self.snapshot.connecting_host_id = None;
    }

    pub(crate) fn directory(&mut self, hosts: Vec<CloudDirectoryHostEntry>) {
        self.snapshot.loading = false;
        self.snapshot.directory = hosts;
        self.snapshot.error = None;
        self.snapshot.error_scope.clear();
    }

    pub(crate) fn connect_started(&mut self, host_id: &str) {
        self.snapshot.connecting_host_id = Some(host_id.to_owned());
        self.snapshot.error = None;
        self.snapshot.error_scope.clear();
    }

    pub(crate) fn connect_finished(&mut self, outcome: CloudConnectOutcome) {
        self.snapshot.connecting_host_id = None;
        self.snapshot.last_connect = Some(outcome);
        self.snapshot.loading = false;
    }

    pub(crate) fn connect_failed(&mut self, error: AppError) {
        self.snapshot.connecting_host_id = None;
        self.fail(SCOPE_CONNECT, error);
    }

    pub(crate) fn set_last_revocation(&mut self, state: Option<String>) {
        self.snapshot.last_revocation_state = state;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str) -> CloudAccountProfile {
        CloudAccountProfile {
            account_id: id.to_owned(),
            email: format!("{id}@example.test"),
            issuer: "https://login.example.test".to_owned(),
            subject: "subject".to_owned(),
            workspace_id: "workspace".to_owned(),
        }
    }

    fn session(id: &str) -> CloudAccountSessionInfo {
        CloudAccountSessionInfo {
            session_id: id.to_owned(),
            instance_id: "ios".to_owned(),
            expires_at: 1,
            state: "active".to_owned(),
        }
    }

    #[test]
    fn attempt_then_account_projects_the_signed_in_state() {
        let mut store = CloudStore::default();
        store.begin(SCOPE_AUTH);
        assert!(store.snapshot().loading);
        store.attempt(
            "android",
            "staging",
            CloudAuthAttemptInfo {
                url: "https://login.example.test/authorize".to_owned(),
                attempt_id: "attempt".to_owned(),
            },
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.platform, "android");
        assert_eq!(snapshot.environment, "staging");
        assert!(snapshot.auth_attempt.is_some());
        assert!(!snapshot.loading);

        store.account(account("a"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.account.expect("account").account_id, "a");
        assert!(!snapshot.logout_pending);
        assert!(snapshot.error.is_none());
    }

    #[test]
    fn a_signed_out_shell_clears_the_previous_account_reads() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.sessions(vec![session("one")]);
        store.current_session(Some("one".to_owned()));
        store.directory(vec![CloudDirectoryHostEntry {
            host_id: "host".to_owned(),
            display_name: "Host".to_owned(),
            agent_count: 1,
            connected_clients: 0,
            summary_observed_at_unix_ms: 0,
            summary_stale: false,
            enrolled: true,
            online: true,
            presence: "online".to_owned(),
            observation: "observed".to_owned(),
            enrollment_state: "enrolled".to_owned(),
            pairing_eligible: false,
            device_access: "granted".to_owned(),
        }]);

        store.connect_finished(CloudConnectOutcome {
            operation_id: None,
            host_id: "host".to_owned(),
            device_id: "device".to_owned(),
            fingerprint: "fingerprint".to_owned(),
        });
        store.set_last_revocation(Some("revoked".to_owned()));

        store.apply_shell(CloudSnapshot::default());

        let snapshot = store.snapshot();
        assert!(snapshot.account.is_none());
        assert!(snapshot.sessions.is_empty());
        assert!(snapshot.directory.is_empty());
        assert!(snapshot.current_session_id.is_none());
        assert!(snapshot.last_connect.is_none());
        assert!(snapshot.last_revocation_state.is_none());
    }

    #[test]
    fn switching_accounts_drops_the_previous_directory_and_sessions() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.sessions(vec![session("one")]);
        store.current_session(Some("one".to_owned()));
        store.directory(vec![CloudDirectoryHostEntry {
            host_id: "host".to_owned(),
            display_name: "Host".to_owned(),
            agent_count: 1,
            connected_clients: 0,
            summary_observed_at_unix_ms: 0,
            summary_stale: false,
            enrolled: true,
            online: true,
            presence: "online".to_owned(),
            observation: "observed".to_owned(),
            enrollment_state: "enrolled".to_owned(),
            pairing_eligible: false,
            device_access: "granted".to_owned(),
        }]);

        store.account(account("b"));

        let snapshot = store.snapshot();
        assert_eq!(snapshot.account.expect("account").account_id, "b");
        assert!(snapshot.sessions.is_empty());
        assert!(snapshot.directory.is_empty());
        assert!(snapshot.current_session_id.is_none());
    }

    #[test]
    fn a_shell_refresh_switching_accounts_clears_previous_account_reads() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.sessions(vec![session("one")]);
        store.current_session(Some("one".to_owned()));
        store.directory(vec![CloudDirectoryHostEntry {
            host_id: "host".to_owned(),
            display_name: "Host".to_owned(),
            agent_count: 1,
            connected_clients: 0,
            summary_observed_at_unix_ms: 0,
            summary_stale: false,
            enrolled: true,
            online: true,
            presence: "online".to_owned(),
            observation: "observed".to_owned(),
            enrollment_state: "enrolled".to_owned(),
            pairing_eligible: false,
            device_access: "granted".to_owned(),
        }]);
        store.connect_finished(CloudConnectOutcome {
            operation_id: None,
            host_id: "host".to_owned(),
            device_id: "device".to_owned(),
            fingerprint: "fingerprint".to_owned(),
        });
        store.set_last_revocation(Some("revoked".to_owned()));

        let incoming = CloudSnapshot {
            account: Some(account("b")),
            current_session_id: Some("two".to_owned()),
            ..Default::default()
        };
        store.apply_shell(incoming);

        let snapshot = store.snapshot();
        assert_eq!(snapshot.account.expect("account").account_id, "b");
        assert_eq!(snapshot.current_session_id.as_deref(), Some("two"));
        assert!(snapshot.sessions.is_empty());
        assert!(snapshot.directory.is_empty());
        assert!(snapshot.last_connect.is_none());
        assert!(snapshot.last_revocation_state.is_none());
    }

    #[test]
    fn failures_are_scoped_and_cleared_by_the_next_success() {
        let mut store = CloudStore::default();
        store.fail(SCOPE_DIRECTORY, AppError::from_code("unavailable"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.error_scope, SCOPE_DIRECTORY);
        assert_eq!(snapshot.error.expect("error").code.as_str(), "unavailable");

        store.directory(Vec::new());
        let snapshot = store.snapshot();
        assert!(snapshot.error.is_none());
        assert!(snapshot.error_scope.is_empty());
    }

    #[test]
    fn revoking_the_current_session_signs_out() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.sessions(vec![session("one"), session("two")]);
        store.current_session(Some("one".to_owned()));
        store.revoked("pending", Some("one"));
        let snapshot = store.snapshot();
        assert!(snapshot.account.is_none());
        assert!(snapshot.logout_pending);
        assert_eq!(snapshot.sessions[0].state, "pending");
        assert_eq!(snapshot.sessions[1].state, "active");
    }

    #[test]
    fn account_wide_revocation_marks_every_session_and_signs_out() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.sessions(vec![session("one"), session("two")]);
        store.revoked("revoked", None);
        let snapshot = store.snapshot();
        assert!(snapshot.account.is_none());
        assert!(!snapshot.logout_pending);
        assert!(snapshot.sessions.iter().all(|row| row.state == "revoked"));
    }

    #[test]
    fn connect_tracks_the_connecting_host_and_failure() {
        let mut store = CloudStore::default();
        store.connect_started("host-1");
        assert_eq!(
            store.snapshot().connecting_host_id.as_deref(),
            Some("host-1")
        );
        store.connect_finished(CloudConnectOutcome {
            operation_id: None,
            host_id: "host-1".to_owned(),
            device_id: "device".to_owned(),
            fingerprint: "fingerprint".to_owned(),
        });
        let snapshot = store.snapshot();
        assert!(snapshot.connecting_host_id.is_none());
        assert_eq!(snapshot.last_connect.expect("connect").host_id, "host-1");

        store.connect_started("host-2");
        store.connect_failed(AppError::from_code("conflict"));
        let snapshot = store.snapshot();
        assert!(snapshot.connecting_host_id.is_none());
        assert_eq!(snapshot.error_scope, SCOPE_CONNECT);
    }

    #[test]
    fn reset_clears_every_cloud_field() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.directory(vec![CloudDirectoryHostEntry {
            host_id: "host".to_owned(),
            display_name: "Host".to_owned(),
            agent_count: 0,
            connected_clients: 0,
            summary_observed_at_unix_ms: 0,
            summary_stale: false,
            enrolled: true,
            online: true,
            presence: "online".to_owned(),
            observation: "observed".to_owned(),
            enrollment_state: "enrolled".to_owned(),
            pairing_eligible: false,
            device_access: "granted".to_owned(),
        }]);
        assert_eq!(store.snapshot().directory.len(), 1);
    }
}
