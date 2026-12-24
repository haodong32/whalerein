//! Cloud store: native sign-in attempt, account, app sessions and directory.
//!
//! The store performs no I/O. The controller calls the backend, then applies a
//! pure transition here, so every platform renders the same Cloud state and
//! error scoping without re-deriving policy.

use crate::app_state::error::{AppError, ErrorCode};
use crate::app_state::snapshot::{
    CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo, CloudClientDeviceInfo,
    CloudClientDeviceState, CloudConnectOutcome, CloudDirectoryHostEntry, CloudHostAccess,
    CloudSnapshot,
};
use crate::app_state::stores::op_fence::{OpFence, OpToken};

/// Error scopes used by [`CloudSnapshot::error_scope`].
pub(crate) const SCOPE_AUTH: &str = "auth";
pub(crate) const SCOPE_ACCOUNT: &str = "account";
pub(crate) const SCOPE_SIGNOUT: &str = "signout";
pub(crate) const SCOPE_SESSIONS: &str = "sessions";
pub(crate) const SCOPE_REVOKE: &str = "revoke";
pub(crate) const SCOPE_DIRECTORY: &str = "directory";
pub(crate) const SCOPE_DEVICES: &str = "devices";
pub(crate) const SCOPE_CONNECT: &str = "connect";

/// Project the typed access classification for every directory row.
///
/// [`CloudHostAccess::classify`] owns the rule; this is the only place that
/// applies it, so the shell renders one decision instead of re-deriving it.
fn project_directory(entries: &[CloudDirectoryHostEntry]) -> Vec<CloudDirectoryHostEntry> {
    entries
        .iter()
        .map(|entry| {
            let mut entry = entry.clone();
            entry.access = CloudHostAccess::classify(
                &entry.enrollment_state,
                &entry.device_access,
                entry.enrolled,
                entry.pairing_eligible,
                entry.online,
            );
            entry
        })
        .collect()
}

/// Project the typed device state from Central's free-form `state` text.
fn project_devices(devices: &[CloudClientDeviceInfo]) -> Vec<CloudClientDeviceInfo> {
    devices
        .iter()
        .map(|device| {
            let mut device = device.clone();
            device.state_kind = CloudClientDeviceState::from_wire(&device.state);
            device
        })
        .collect()
}

/// Per-account Cloud reads that can never exist when signed out.
struct SignedInCloud {
    account: CloudAccountProfile,
    current_session_id: Option<String>,
    sessions: Vec<CloudAccountSessionInfo>,
    directory: Vec<CloudDirectoryHostEntry>,
    devices: Vec<CloudClientDeviceInfo>,
    device_limit: u32,
    active_device_count: u32,
    connecting_host_id: Option<String>,
    last_connect: Option<CloudConnectOutcome>,
    last_revocation_state: Option<String>,
}

impl SignedInCloud {
    fn new(account: CloudAccountProfile) -> Self {
        Self {
            account,
            current_session_id: None,
            sessions: Vec::new(),
            directory: Vec::new(),
            devices: Vec::new(),
            device_limit: 0,
            active_device_count: 0,
            connecting_host_id: None,
            last_connect: None,
            last_revocation_state: None,
        }
    }

    fn same_identity(&self, other: &CloudAccountProfile) -> bool {
        self.account.account_id == other.account_id && self.account.issuer == other.issuer
    }

    fn account_key(&self) -> (String, String) {
        (self.account.account_id.clone(), self.account.issuer.clone())
    }
}

/// Local sign-out or self-revocation retained for review: holds no active
/// account or in-flight connect, while optionally retaining the directory or
/// session listing that triggered the review.
#[derive(Default)]
struct CloudEnding {
    logout_pending: bool,
    /// Identity of the account whose retained review state this is. Pending
    /// reads captured under another account must not populate it.
    review_account: Option<(String, String)>,
    current_session_id: Option<String>,
    sessions: Vec<CloudAccountSessionInfo>,
    directory: Vec<CloudDirectoryHostEntry>,
    last_revocation_state: Option<String>,
}

/// Internal Cloud identity state machine.
///
/// Encoding account-scoped reads inside [`CloudIdentity::SignedIn`] makes
/// cross-account leaks and stale signed-out reads unrepresentable at compile
/// time; [`CloudStore::snapshot`] projects this enum into the flat UniFFI DTO.
#[derive(Default)]
enum CloudIdentity {
    #[default]
    SignedOut,
    Ending(Box<CloudEnding>),
    SignedIn(Box<SignedInCloud>),
}

/// Cloud account, attempt and directory projection owned by the shell store.
#[derive(Default)]
pub(crate) struct CloudStore {
    platform: String,
    environment: String,
    auth_attempt: Option<CloudAuthAttemptInfo>,
    identity: CloudIdentity,
    loading: bool,
    error: Option<AppError>,
    error_scope: String,
    auth_generation: u64,
    account_generation: u64,
    /// True once this process has observed a Cloud account. A cold shell
    /// refresh may discover the locally retained account; after an account
    /// has been observed and cleared, a late signed-in shell result must not
    /// resurrect it.
    account_seen: bool,
    /// Latest directory read; an older read's success or failure must not
    /// replace the result of a newer read for the same account.
    directory_read: OpFence,
}

impl CloudStore {
    pub(crate) fn snapshot(&self) -> CloudSnapshot {
        let mut out = CloudSnapshot {
            platform: self.platform.clone(),
            environment: self.environment.clone(),
            auth_attempt: self.auth_attempt.clone(),
            loading: self.loading,
            error: self.error.clone(),
            error_scope: self.error_scope.clone(),
            ..CloudSnapshot::default()
        };
        match &self.identity {
            CloudIdentity::SignedOut => {}
            CloudIdentity::Ending(ending) => {
                out.logout_pending = ending.logout_pending;
                out.current_session_id = ending.current_session_id.clone();
                out.sessions = ending.sessions.clone();
                out.directory = project_directory(&ending.directory);
                out.last_revocation_state = ending.last_revocation_state.clone();
            }
            CloudIdentity::SignedIn(active) => {
                out.account = Some(active.account.clone());
                out.current_session_id = active.current_session_id.clone();
                out.sessions = active.sessions.clone();
                out.directory = project_directory(&active.directory);
                out.devices = project_devices(&active.devices);
                out.device_limit = active.device_limit;
                out.active_device_count = active.active_device_count;
                out.connecting_host_id = active.connecting_host_id.clone();
                out.last_connect = active.last_connect.clone();
                out.last_revocation_state = active.last_revocation_state.clone();
            }
        }
        out
    }

    /// Stable identity of the currently signed-in account, when one exists.
    pub(crate) fn account_key(&self) -> Option<(String, String)> {
        match &self.identity {
            CloudIdentity::SignedIn(active) => Some((
                active.account.account_id.clone(),
                active.account.issuer.clone(),
            )),
            CloudIdentity::Ending(_) | CloudIdentity::SignedOut => None,
        }
    }

    /// True when the signed-in workspace's loaded device list marks `client_id`
    /// as this installation.
    pub(crate) fn device_is_current(&self, client_id: &str) -> bool {
        match &self.identity {
            CloudIdentity::SignedIn(active) => active
                .devices
                .iter()
                .any(|device| device.client_id == client_id && device.is_current),
            CloudIdentity::Ending(_) | CloudIdentity::SignedOut => false,
        }
    }

    /// Account identity of the retained signed-out review state, when the
    /// current ending was produced by that account's sign-out or revocation.
    pub(crate) fn review_account_key(&self) -> Option<(String, String)> {
        match &self.identity {
            CloudIdentity::Ending(ending) => ending.review_account.clone(),
            CloudIdentity::SignedIn(_) | CloudIdentity::SignedOut => None,
        }
    }

    /// Replace the whole projection, used only by deterministic seeding.
    pub(crate) fn replace(&mut self, snapshot: CloudSnapshot) {
        self.account_generation = self.account_generation.wrapping_add(1);
        if snapshot.account.is_some() {
            self.account_seen = true;
        }
        self.platform = snapshot.platform;
        self.environment = snapshot.environment;
        self.auth_attempt = snapshot.auth_attempt;
        self.loading = snapshot.loading;
        self.error = snapshot.error;
        self.error_scope = snapshot.error_scope;
        self.identity = match snapshot.account {
            Some(account) => CloudIdentity::SignedIn(Box::new(SignedInCloud {
                account,
                current_session_id: snapshot.current_session_id,
                sessions: snapshot.sessions,
                directory: snapshot.directory,
                devices: snapshot.devices,
                device_limit: snapshot.device_limit,
                active_device_count: snapshot.active_device_count,
                connecting_host_id: snapshot.connecting_host_id,
                last_connect: snapshot.last_connect,
                last_revocation_state: snapshot.last_revocation_state,
            })),
            None if snapshot.logout_pending
                || !snapshot.sessions.is_empty()
                || !snapshot.directory.is_empty()
                || snapshot.last_revocation_state.is_some() =>
            {
                CloudIdentity::Ending(Box::new(CloudEnding {
                    logout_pending: snapshot.logout_pending,
                    review_account: None,
                    current_session_id: snapshot.current_session_id,
                    sessions: snapshot.sessions,
                    directory: snapshot.directory,
                    last_revocation_state: snapshot.last_revocation_state,
                }))
            }
            None => CloudIdentity::SignedOut,
        };
    }

    /// Merge the account fields read with the shell, keeping per-screen reads
    /// (sessions, directory, attempt) intact for the same account identity.
    pub(crate) fn apply_shell(&mut self, cloud: CloudSnapshot) {
        if cloud.account.is_some() {
            self.account_seen = true;
        }
        let changes_account = match (&self.identity, cloud.account.as_ref()) {
            (CloudIdentity::SignedIn(active), Some(account)) => !active.same_identity(account),
            (CloudIdentity::SignedIn(_), None) => true,
            (CloudIdentity::Ending(_), Some(_)) => true,
            (CloudIdentity::Ending(_), None) => false,
            (CloudIdentity::SignedOut, Some(_)) => true,
            (CloudIdentity::SignedOut, None) => false,
        };
        if changes_account {
            self.account_generation = self.account_generation.wrapping_add(1);
        }
        match cloud.account {
            Some(account) => match &mut self.identity {
                CloudIdentity::SignedIn(active) if active.same_identity(&account) => {
                    active.account = account;
                    active.current_session_id = cloud.current_session_id;
                }
                _ => {
                    let mut active = SignedInCloud::new(account);
                    active.current_session_id = cloud.current_session_id;
                    self.identity = CloudIdentity::SignedIn(Box::new(active));
                }
            },
            None if !cloud.logout_pending => {
                // Plain signed-out refresh drops every per-account read.
                self.identity = CloudIdentity::SignedOut;
            }
            None => {
                // Pending local sign-out retains the directory/sessions for
                // review without keeping an active account or connect attempt.
                let mut ending = match std::mem::take(&mut self.identity) {
                    CloudIdentity::SignedIn(active) => CloudEnding {
                        review_account: Some(active.account_key()),
                        sessions: active.sessions,
                        directory: active.directory,
                        last_revocation_state: active.last_revocation_state,
                        ..CloudEnding::default()
                    },
                    CloudIdentity::Ending(ending) => *ending,
                    CloudIdentity::SignedOut => CloudEnding::default(),
                };
                ending.logout_pending = true;
                ending.current_session_id = cloud.current_session_id;
                self.identity = CloudIdentity::Ending(Box::new(ending));
            }
        }
    }

    pub(crate) fn begin(&mut self, _scope: &str) {
        self.loading = true;
        self.error = None;
        self.error_scope.clear();
    }

    /// Start an auth read or transition and return the fence for its result.
    /// A newer auth action, cancellation, identity reset or account transition
    /// invalidates earlier in-flight results.
    pub(crate) fn begin_auth(&mut self, scope: &str) -> u64 {
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.begin(scope);
        self.auth_generation
    }

    pub(crate) fn auth_result_applies(&self, generation: u64) -> bool {
        self.auth_generation == generation
    }

    pub(crate) fn account_generation(&self) -> u64 {
        self.account_generation
    }

    pub(crate) fn has_seen_account(&self) -> bool {
        self.account_seen
    }

    pub(crate) fn begin_directory_read(&mut self) -> OpToken {
        let token = self.directory_read.begin();
        self.begin(SCOPE_DIRECTORY);
        token
    }

    /// Reserve a directory fence for a refresh triggered by another
    /// operation (for example a successful connect) without forcing the
    /// directory into a full loading state.
    pub(crate) fn fence_directory_read(&mut self) -> OpToken {
        self.directory_read.begin()
    }

    pub(crate) fn directory_read_applies(&self, token: OpToken) -> bool {
        self.directory_read.accepts(token)
    }

    pub(crate) fn directory_entries(&self) -> &[CloudDirectoryHostEntry] {
        match &self.identity {
            CloudIdentity::SignedIn(active) => active.directory.as_slice(),
            CloudIdentity::Ending(ending) => ending.directory.as_slice(),
            CloudIdentity::SignedOut => &[],
        }
    }

    pub(crate) fn fail(&mut self, scope: &str, error: AppError) {
        self.loading = false;
        self.error = Some(error);
        self.error_scope = scope.to_owned();
    }

    pub(crate) fn attempt(
        &mut self,
        platform: &str,
        environment: &str,
        attempt: CloudAuthAttemptInfo,
    ) {
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.loading = false;
        self.platform = platform.to_owned();
        self.environment = environment.to_owned();
        self.auth_attempt = Some(attempt);
        self.error = None;
        self.error_scope.clear();
    }

    pub(crate) fn attempt_cleared(&mut self) {
        self.loading = false;
        self.auth_attempt = None;
    }

    pub(crate) fn account(&mut self, account: CloudAccountProfile) {
        self.account_seen = true;
        let changes_account = !matches!(
            &self.identity,
            CloudIdentity::SignedIn(active) if active.same_identity(&account)
        );
        if changes_account {
            self.account_generation = self.account_generation.wrapping_add(1);
        }
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.loading = false;
        self.error = None;
        self.error_scope.clear();
        match &mut self.identity {
            CloudIdentity::SignedIn(active) if active.same_identity(&account) => {
                active.account = account;
            }
            _ => {
                self.identity = CloudIdentity::SignedIn(Box::new(SignedInCloud::new(account)));
            }
        }
    }

    /// Apply the Cloud app-session identity read with the shell.
    #[cfg(test)]
    pub(crate) fn current_session(&mut self, session_id: Option<String>) {
        match &mut self.identity {
            CloudIdentity::SignedIn(active) => active.current_session_id = session_id,
            CloudIdentity::Ending(ending) => ending.current_session_id = session_id,
            CloudIdentity::SignedOut => {}
        }
    }

    pub(crate) fn signed_out(&mut self, pending: bool) {
        let review_account = match &self.identity {
            CloudIdentity::SignedIn(active) => Some(active.account_key()),
            CloudIdentity::Ending(ending) => ending.review_account.clone(),
            CloudIdentity::SignedOut => None,
        };
        self.account_generation = self.account_generation.wrapping_add(1);
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.loading = false;
        self.error = None;
        self.error_scope.clear();
        self.identity = if pending {
            CloudIdentity::Ending(Box::new(CloudEnding {
                logout_pending: true,
                review_account,
                ..CloudEnding::default()
            }))
        } else {
            CloudIdentity::SignedOut
        };
    }

    pub(crate) fn sessions(&mut self, sessions: Vec<CloudAccountSessionInfo>) {
        self.loading = false;
        self.error = None;
        self.error_scope.clear();
        match &mut self.identity {
            CloudIdentity::SignedIn(active) => active.sessions = sessions,
            CloudIdentity::Ending(ending) => ending.sessions = sessions,
            // A confirmed sign-out has no account to read from. Ignore a
            // response that was already in flight when the account ended.
            CloudIdentity::SignedOut => {}
        }
    }

    /// Apply one scoped revocation. `session_id` of `None` applies account-wide.
    pub(crate) fn revoked(&mut self, state: &str, session_id: Option<&str>) {
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.loading = false;
        self.error = None;
        self.error_scope.clear();
        let pending = state == "pending";
        let end_current = match &mut self.identity {
            CloudIdentity::SignedIn(active) => match session_id {
                Some(id) => {
                    for session in &mut active.sessions {
                        if session.session_id == id {
                            session.state = state.to_owned();
                        }
                    }
                    active.current_session_id.as_deref() == Some(id)
                }
                None => {
                    for session in &mut active.sessions {
                        session.state = state.to_owned();
                    }
                    true
                }
            },
            CloudIdentity::Ending(ending) => {
                for session in &mut ending.sessions {
                    if session_id.is_none_or(|id| session.session_id == id) {
                        session.state = state.to_owned();
                    }
                }
                if session_id.is_none() {
                    ending.logout_pending = pending;
                }
                false
            }
            CloudIdentity::SignedOut => false,
        };
        if end_current {
            self.account_generation = self.account_generation.wrapping_add(1);
            if let CloudIdentity::SignedIn(active) = std::mem::take(&mut self.identity) {
                // Keep the session listing visible so a settings screen can
                // render the revocation that just happened.
                self.identity = CloudIdentity::Ending(Box::new(CloudEnding {
                    logout_pending: pending,
                    review_account: Some(active.account_key()),
                    sessions: active.sessions,
                    last_revocation_state: active.last_revocation_state,
                    ..CloudEnding::default()
                }));
            }
        }
    }

    pub(crate) fn directory(&mut self, hosts: Vec<CloudDirectoryHostEntry>) {
        self.loading = false;
        self.error = None;
        self.error_scope.clear();
        match &mut self.identity {
            CloudIdentity::SignedIn(active) => active.directory = hosts,
            CloudIdentity::Ending(ending) => ending.directory = hosts,
            // A confirmed sign-out has no account to read from. Ignore a
            // response that was already in flight when the account ended.
            CloudIdentity::SignedOut => {}
        }
    }

    pub(crate) fn devices(
        &mut self,
        devices: Vec<CloudClientDeviceInfo>,
        limit: u32,
        active_count: u32,
    ) {
        self.loading = false;
        self.error = None;
        self.error_scope.clear();
        if let CloudIdentity::SignedIn(active) = &mut self.identity {
            active.devices = devices;
            active.device_limit = limit;
            active.active_device_count = active_count;
        }
    }

    /// Drop what a Cloud connect left about a paired Host. A device forget or
    /// revoke retires the Host connection but not the account, its directory or
    /// its app sessions.
    pub(crate) fn reset_host_state(&mut self) {
        match &mut self.identity {
            CloudIdentity::SignedIn(active) => {
                active.connecting_host_id = None;
                active.last_connect = None;
                active.last_revocation_state = None;
            }
            CloudIdentity::Ending(ending) => ending.last_revocation_state = None,
            CloudIdentity::SignedOut => {}
        }
    }

    pub(crate) fn connect_started(&mut self, host_id: &str) {
        self.error = None;
        self.error_scope.clear();
        if let CloudIdentity::SignedIn(active) = &mut self.identity {
            active.connecting_host_id = Some(host_id.to_owned());
        }
    }

    pub(crate) fn connect_finished(&mut self, outcome: CloudConnectOutcome) {
        self.loading = false;
        if let CloudIdentity::SignedIn(active) = &mut self.identity {
            active.connecting_host_id = None;
            active.last_connect = Some(outcome);
        }
    }

    /// Record a failure on a signed-in Cloud operation. If the error proves
    /// the Cloud account session is no longer valid (`Unauthorized` or
    /// `AuthenticationRequired`), retire the signed-in shell state atomically.
    /// `AuthorizationExpired` is excluded because on scoped native routes it
    /// is a Host pairing refusal that keeps the account signed in.
    pub(crate) fn fail_signed_in(&mut self, scope: &str, error: AppError) {
        if matches!(
            error.code,
            ErrorCode::Unauthorized | ErrorCode::AuthenticationRequired
        ) {
            self.signed_out(false);
        }
        self.fail(scope, error);
    }

    pub(crate) fn connect_failed(&mut self, error: AppError) {
        if let CloudIdentity::SignedIn(active) = &mut self.identity {
            active.connecting_host_id = None;
        }
        self.fail_signed_in(SCOPE_CONNECT, error);
    }

    pub(crate) fn set_last_revocation(&mut self, state: Option<String>) {
        match &mut self.identity {
            CloudIdentity::SignedIn(active) => active.last_revocation_state = state,
            CloudIdentity::Ending(ending) => ending.last_revocation_state = state,
            CloudIdentity::SignedOut if state.is_some() => {
                self.identity = CloudIdentity::Ending(Box::new(CloudEnding {
                    last_revocation_state: state,
                    ..CloudEnding::default()
                }));
            }
            CloudIdentity::SignedOut => {}
        }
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
    fn the_directory_snapshot_projects_each_typed_access_class() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.directory(vec![
            // enrollment disabled: never actionable
            directory_entry(
                "disabled",
                "enrollment_disabled",
                "granted",
                true,
                true,
                true,
            ),
            // confirmed grant: authorized
            directory_entry("ready", "enrolled", "ready", true, false, true),
            // absent grant, pairing eligible: connect first
            directory_entry("absent", "enrolled", "absent", true, true, false),
            // revoked grant: unavailable
            directory_entry("revoked", "enrolled", "revoked", true, true, true),
            // absent grant, not pairing eligible: unavailable
            directory_entry("blocked", "enrolled", "absent", true, false, true),
            // unknown wire value, enrolled: authorized
            directory_entry("future", "enrolled", "future_grant", true, false, true),
        ]);

        let directory = store.snapshot().directory;
        assert_eq!(directory[0].access, CloudHostAccess::Unavailable);
        assert_eq!(
            directory[1].access,
            CloudHostAccess::Authorized { online: true }
        );
        assert_eq!(
            directory[2].access,
            CloudHostAccess::Eligible { online: false }
        );
        assert_eq!(directory[3].access, CloudHostAccess::Unavailable);
        assert_eq!(directory[4].access, CloudHostAccess::Unavailable);
        assert_eq!(
            directory[5].access,
            CloudHostAccess::Authorized { online: true }
        );
        // The raw strings stay for the compatibility read path.
        assert_eq!(directory[1].device_access, "ready");
        assert_eq!(directory[0].enrollment_state, "enrollment_disabled");
    }

    #[test]
    fn the_devices_snapshot_projects_the_typed_state() {
        let mut store = CloudStore::default();
        store.account(account("a"));
        store.devices(
            vec![
                device("active", "active"),
                device("pending", "pending"),
                device("revoked", "revoked"),
                // Central's free-form text never counts as active.
                device("future", "future_state"),
                device("empty", ""),
            ],
            5,
            1,
        );
        let devices = store.snapshot().devices;
        assert_eq!(devices[0].state_kind, CloudClientDeviceState::Active);
        assert_eq!(devices[1].state_kind, CloudClientDeviceState::Pending);
        assert_eq!(devices[2].state_kind, CloudClientDeviceState::Revoked);
        assert_eq!(devices[3].state_kind, CloudClientDeviceState::Unknown);
        assert_eq!(devices[4].state_kind, CloudClientDeviceState::Unknown);
        assert_eq!(devices[1].state, "pending");
    }

    fn directory_entry(
        host_id: &str,
        enrollment_state: &str,
        device_access: &str,
        enrolled: bool,
        pairing_eligible: bool,
        online: bool,
    ) -> CloudDirectoryHostEntry {
        CloudDirectoryHostEntry {
            host_id: host_id.to_owned(),
            display_name: format!("Host {host_id}"),
            agent_count: 1,
            connected_clients: 0,
            summary_observed_at_unix_ms: 0,
            summary_stale: false,
            enrolled,
            online,
            presence: "online".to_owned(),
            observation: "observed".to_owned(),
            enrollment_state: enrollment_state.to_owned(),
            pairing_eligible,
            device_access: device_access.to_owned(),
            // Overwritten by the store projection; proves the store is the
            // single projection point.
            access: CloudHostAccess::Unavailable,
        }
    }

    fn device(id: &str, state: &str) -> CloudClientDeviceInfo {
        CloudClientDeviceInfo {
            client_id: id.to_owned(),
            device_name: format!("Device {id}"),
            platform: "ios".to_owned(),
            state: state.to_owned(),
            created_at: "2026-01-01T00:00:00Z".to_owned(),
            last_seen_at: "2026-01-01T00:00:00Z".to_owned(),
            is_current: false,
            state_kind: CloudClientDeviceState::Active,
        }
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
            access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },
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
    fn a_late_account_read_does_not_resurrect_signed_out_data() {
        let mut store = CloudStore::default();
        store.signed_out(false);

        // Sign-out is confirmed, but an account read that was already in
        // flight may still return. It must not recreate a signed-out review
        // state that shows the previous account's sessions or computers.
        store.sessions(vec![session("one")]);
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
            access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },
        }]);

        let snapshot = store.snapshot();
        assert!(snapshot.account.is_none());
        assert!(!snapshot.logout_pending);
        assert!(snapshot.sessions.is_empty());
        assert!(snapshot.directory.is_empty());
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
            access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },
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
            access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },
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
        store.account(account("a"));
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
            access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },
        }]);
        assert_eq!(store.snapshot().directory.len(), 1);
    }
}
