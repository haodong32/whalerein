//! Shell store: pairing/account state, Host list, active Host and recovery.

use std::collections::HashMap;

use crate::api::{ConnectionSnapshot, HostInfo};

use crate::app_state::backend::{RetainedOperation, RetainedOperations, ShellStatus};
use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    AppCachedMessageEvidence, AppMessageRead, AppPairingOutcome, AppPairingPrompt,
    AppRetainedOperation, AuthState, HostRow, LastSessionRef, RecoverySignal, ShellSnapshot,
};
use crate::app_state::stores::cloud::CloudStore;
use crate::app_state::stores::conversation::command_view;
use crate::app_state::stores::pairing::PairingStore;

#[derive(Default)]
pub(crate) struct ShellStore {
    revision: u64,
    auth: AuthState,
    hosts: Vec<HostRow>,
    active_host: Option<String>,
    default_host: Option<String>,
    last_session: Option<LastSessionRef>,
    connections: HashMap<String, ConnectionSnapshot>,
    loading: bool,
    error: Option<AppError>,
    recovery: Vec<RecoverySignal>,
    service: String,
    config_path: String,
    data_dir: String,
    testing_environment: Option<String>,
    instance_id: Option<String>,
    account_state: String,
    remote_signout_pending: bool,
    device_access: String,
    last_revocation_state: Option<String>,
    retained_operations: Vec<AppRetainedOperation>,
    pending_operations: Vec<AppRetainedOperation>,
    cached_message: Option<AppCachedMessageEvidence>,
    last_read_message: Option<AppMessageRead>,
    cloud: CloudStore,
    pairing: PairingStore,
}

impl ShellStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn snapshot(&self) -> ShellSnapshot {
        ShellSnapshot {
            revision: self.revision,
            auth: self.auth,
            hosts: self
                .hosts
                .iter()
                .map(|host| {
                    let mut row = host.clone();
                    if let Some(connection) = self.connections.get(&host.host_id) {
                        row.connection_state = Some(connection.state.as_str().to_owned());
                        row.connection_code = connection.code.clone();
                        row.connection_since_unix_ms = connection.since_unix_ms;
                    }
                    row
                })
                .collect(),
            active_host: self.active_host.clone(),
            default_host: self.default_host.clone(),
            last_session: self.last_session.clone(),
            loading: self.loading,
            error: self.error.clone(),
            recovery: self.recovery.clone(),
            service: self.service.clone(),
            config_path: self.config_path.clone(),
            data_dir: self.data_dir.clone(),
            testing_environment: self.testing_environment.clone(),
            instance_id: self.instance_id.clone(),
            account_state: self.account_state.clone(),
            remote_signout_pending: self.remote_signout_pending,
            device_access: self.device_access.clone(),
            last_revocation_state: self.last_revocation_state.clone(),
            cloud: self.cloud.snapshot(),
            pairing: self.pairing.snapshot(),
            retained_operations: self.retained_operations.clone(),
            pending_operations: self.pending_operations.clone(),
            cached_message: self.cached_message.clone(),
            last_read_message: self.last_read_message.clone(),
        }
    }

    /// Replace both local journal projections.
    pub(crate) fn apply_retained_operations(&mut self, operations: RetainedOperations) {
        self.retained_operations = operations.retained.iter().map(retained_operation).collect();
        self.retained_operations
            .sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        self.pending_operations = operations.pending.iter().map(retained_operation).collect();
        self.pending_operations
            .sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        self.bump();
    }

    /// Replace one projected operation in its journal list.
    pub(crate) fn apply_operation(&mut self, view: AppRetainedOperation) {
        let list = if view.kind == "send" {
            &mut self.retained_operations
        } else {
            &mut self.pending_operations
        };
        if let Some(existing) = list
            .iter_mut()
            .find(|existing| existing.operation_id == view.operation_id)
        {
            *existing = view;
        } else {
            list.push(view);
            list.sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        }
        self.bump();
    }

    /// Record cold-launch cache evidence without opening a conversation.
    pub(crate) fn apply_cached_message(&mut self, evidence: AppCachedMessageEvidence) {
        self.cached_message = Some(evidence);
        self.bump();
    }

    /// Record the latest exact history read.
    pub(crate) fn apply_message_read(&mut self, read: AppMessageRead) {
        self.last_read_message = Some(read);
        self.bump();
    }

    /// Apply one recovered control or pairing operation in place.
    pub(crate) fn apply_recovered_operation(&mut self, operation: RetainedOperation) {
        let view = retained_operation(&operation);
        let list = if view.kind == "send" {
            &mut self.retained_operations
        } else {
            &mut self.pending_operations
        };
        if let Some(existing) = list
            .iter_mut()
            .find(|existing| existing.operation_id == view.operation_id)
        {
            *existing = view;
        } else {
            list.push(view);
            list.sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        }
        self.bump();
    }

    pub(crate) fn begin_load(&mut self) {
        self.loading = true;
        self.error = None;
        self.bump();
    }

    pub(crate) fn apply(&mut self, status: ShellStatus) {
        self.loading = false;
        self.error = None;
        let cloud_signed_out = (status.service == "whalerein_cloud" && !status.signed_in)
            || status.device_access == "sign_in_required";
        self.auth = if status.paired && !cloud_signed_out {
            AuthState::Paired
        } else if status.signed_in {
            AuthState::SignedIn
        } else {
            AuthState::SignedOut
        };
        self.hosts = status.hosts.iter().map(host_row).collect::<Vec<HostRow>>();
        self.connections = status
            .connections
            .into_iter()
            .map(|connection| (connection.host_id.clone(), connection))
            .collect();
        self.default_host = status.default_host;
        self.last_session = status.last_session;
        let still_present = self
            .active_host
            .as_deref()
            .is_some_and(|active| self.hosts.iter().any(|host| host.host_id == active));
        if !still_present {
            self.active_host = self
                .default_host
                .as_deref()
                .filter(|host| self.hosts.iter().any(|row| row.host_id == *host))
                .map(str::to_owned)
                .or_else(|| {
                    self.hosts
                        .iter()
                        .find(|host| host.online)
                        .or_else(|| self.hosts.first())
                        .map(|host| host.host_id.clone())
                });
        }
        self.recovery = status.recovery;
        self.service = status.service;
        self.config_path = status.config_path;
        self.data_dir = status.data_dir;
        self.testing_environment = status.testing_environment;
        self.instance_id = status.instance_id;
        self.account_state = status.account_state;
        self.remote_signout_pending = status.remote_signout_pending;
        self.device_access = status.device_access;
        self.cloud.apply_shell(status.cloud);
        self.bump();
    }

    /// Seed the shell (including the complete Cloud projection) from a
    /// deterministic scenario before the first dispatch.
    pub(crate) fn apply_seed(&mut self, status: ShellStatus) {
        let cloud = status.cloud.clone();
        self.apply(status);
        self.cloud.replace(cloud);
        self.bump();
    }

    pub(crate) fn fail(&mut self, error: AppError) {
        self.loading = false;
        self.error = Some(error);
        self.bump();
    }

    pub(crate) fn set_active_host(&mut self, host_id: Option<String>) {
        let next = match host_id {
            Some(host) if self.hosts.iter().any(|row| row.host_id == host) => Some(host),
            Some(_) => return,
            None => None,
        };
        if next != self.active_host {
            self.active_host = next;
            self.bump();
        }
    }

    /// Clear the active Host only when the disconnected Host owned it.
    pub(crate) fn disconnect_host(&mut self, host_id: &str) {
        if self.active_host.as_deref() == Some(host_id) {
            self.active_host = None;
            self.bump();
        }
    }

    pub(crate) fn set_default_host(&mut self, host_id: Option<String>) {
        if host_id != self.default_host {
            self.default_host = host_id;
            self.bump();
        }
    }

    /// Project the conversation Core persisted for cold-launch routing.
    pub(crate) fn set_last_session(&mut self, session: Option<LastSessionRef>) {
        if session != self.last_session {
            self.last_session = session;
            self.bump();
        }
    }

    /// Apply one authoritative connection transition.
    pub(crate) fn apply_connection(&mut self, snapshot: ConnectionSnapshot) {
        let known = self
            .hosts
            .iter()
            .any(|host| host.host_id == snapshot.host_id);
        if !known {
            return;
        }
        self.connections.insert(snapshot.host_id.clone(), snapshot);
        self.bump();
    }

    pub(crate) fn set_last_revocation(&mut self, state: Option<String>) {
        if state != self.last_revocation_state {
            self.last_revocation_state = state.clone();
            self.cloud.set_last_revocation(state);
            self.bump();
        }
    }

    /// Mutate the Cloud projection and publish the shell store in one step.
    ///
    /// Cloud is a section of the shell snapshot, so every Cloud transition
    /// bumps the shell revision the observers compare.
    pub(crate) fn cloud_mutate(&mut self, change: impl FnOnce(&mut CloudStore)) {
        change(&mut self.cloud);
        self.bump();
    }

    /// Start one pairing attempt and clear the previous terminal result.
    pub(crate) fn begin_pairing(&mut self) {
        self.pairing.begin();
        self.bump();
    }

    /// Publish the confirmed Host prompt with its decision deadline.
    pub(crate) fn apply_pairing_prompt(&mut self, prompt: AppPairingPrompt) {
        self.pairing.prompt(prompt);
        self.bump();
    }

    /// Apply the terminal result of the pairing attempt.
    pub(crate) fn finish_pairing(&mut self, outcome: AppPairingOutcome) {
        self.pairing.finish(outcome);
        self.bump();
    }

    /// Reset identity-scoped view after forget/revoke succeeded.
    ///
    /// Reconstructs from `Default` while keeping only environment/config
    /// metadata so newly added identity-scoped fields cannot silently survive
    /// a forget/revoke transition.
    pub(crate) fn reset_identity(&mut self) {
        *self = Self {
            revision: self.revision,
            auth: AuthState::SignedOut,
            service: std::mem::take(&mut self.service),
            config_path: std::mem::take(&mut self.config_path),
            data_dir: std::mem::take(&mut self.data_dir),
            testing_environment: self.testing_environment.take(),
            instance_id: self.instance_id.take(),
            ..Self::default()
        };
        self.bump();
    }
}

fn retained_operation(operation: &RetainedOperation) -> AppRetainedOperation {
    AppRetainedOperation {
        operation_id: operation.operation_id.clone(),
        kind: operation.kind.clone(),
        host_id: operation.host_id.clone(),
        session_id: operation.session_id.clone(),
        status: operation.status.clone(),
        receipt: operation.receipt.as_ref().map(command_view),
        reply: None,
        content: None,
        read_error: None,
    }
}

fn host_row(host: &HostInfo) -> HostRow {
    HostRow {
        host_id: host.host_id.clone(),
        display_name: host.display_name.clone(),
        online: host.online,
        protocol_version: host.protocol_version,
        agent_count: host.agent_count,
        summary_stale: host.summary_stale,
        connection_state: None,
        connection_code: None,
        connection_since_unix_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operation(id: &str, kind: &str) -> crate::app_state::backend::RetainedOperation {
        crate::app_state::backend::RetainedOperation {
            operation_id: id.to_owned(),
            kind: kind.to_owned(),
            host_id: Some("host".to_owned()),
            session_id: (kind == "send").then(|| "session".to_owned()),
            status: "submitted".to_owned(),
            receipt: None,
        }
    }

    #[test]
    fn retained_operations_are_sorted_and_recovery_updates_in_place() {
        let mut store = ShellStore::default();
        store.apply_retained_operations(RetainedOperations {
            retained: vec![operation("send-b", "send"), operation("send-a", "send")],
            pending: vec![operation("pair", "pairing"), operation("cmd", "control")],
        });
        let snapshot = store.snapshot();
        assert_eq!(snapshot.retained_operations[0].operation_id, "send-a");
        assert_eq!(snapshot.pending_operations[0].operation_id, "cmd");

        let mut recovered = operation("cmd", "control");
        recovered.status = "confirmed".to_owned();
        store.apply_recovered_operation(recovered);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.pending_operations.len(), 2);
        assert_eq!(
            snapshot
                .pending_operations
                .iter()
                .find(|operation| operation.operation_id == "cmd")
                .expect("recovered")
                .status,
            "confirmed"
        );

        store.apply_recovered_operation(operation("extra", "pairing"));
        assert_eq!(store.snapshot().pending_operations.len(), 3);
    }

    #[test]
    fn projected_operation_evidence_and_cache_survive_in_the_snapshot() {
        use crate::app_state::snapshot::{AppMessageReference, AppSendReply};

        let mut store = ShellStore::default();
        store.apply_retained_operations(RetainedOperations {
            retained: vec![operation("send-a", "send")],
            pending: Vec::new(),
        });
        let reference = AppMessageReference {
            session: crate::app_state::snapshot::SessionRef::new("host", "session"),
            message_id: "message-1".to_owned(),
            source_locator: "locator".to_owned(),
            projection_id: "projection".to_owned(),
        };
        let mut view = retained_operation(&operation("send-a", "send"));
        view.status = "confirmed".to_owned();
        view.reply = Some(AppSendReply::Committed {
            reference: reference.clone(),
        });
        view.read_error = Some(AppError::from_code("timeout"));
        store.apply_operation(view);
        let snapshot = store.snapshot();
        let projected = &snapshot.retained_operations[0];
        assert_eq!(projected.status, "confirmed");
        assert!(matches!(
            projected.reply,
            Some(AppSendReply::Committed { .. })
        ));
        assert_eq!(
            projected
                .read_error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("timeout")
        );

        store.apply_cached_message(AppCachedMessageEvidence {
            session: crate::app_state::snapshot::SessionRef::new("host", "session"),
            count: 3,
        });
        assert_eq!(store.snapshot().cached_message.expect("evidence").count, 3);

        store.apply_message_read(AppMessageRead {
            reference,
            message: None,
            error: None,
        });
        assert_eq!(
            store
                .snapshot()
                .last_read_message
                .expect("read")
                .reference
                .message_id,
            "message-1"
        );
    }
    use crate::api::ConnectionState;

    fn host(id: &str, online: bool) -> HostInfo {
        HostInfo {
            host_id: id.into(),
            display_name: format!("Host {id}"),
            online,
            ..HostInfo::default()
        }
    }

    #[test]
    fn signed_out_shell_has_no_hosts() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus::default());
        let snapshot = store.snapshot();
        assert_eq!(snapshot.auth, AuthState::SignedOut);
        assert!(snapshot.hosts.is_empty());
        assert_eq!(snapshot.revision, 1);
    }

    #[test]
    fn paired_shell_selects_the_first_online_host() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            signed_in: true,
            hosts: vec![host("offline", false), host("online", true)],
            recovery: vec![RecoverySignal::PendingCommands { count: 2 }],
            ..ShellStatus::default()
        });
        let snapshot = store.snapshot();
        assert_eq!(snapshot.auth, AuthState::Paired);
        assert_eq!(snapshot.active_host.as_deref(), Some("online"));
        assert_eq!(snapshot.recovery.len(), 1);
        assert_eq!(snapshot.hosts.len(), 2);
    }

    #[test]
    fn signed_in_without_pairing_is_distinct() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: false,
            signed_in: true,
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().auth, AuthState::SignedIn);
    }

    #[test]
    fn cloud_paired_without_sign_in_stays_signed_out() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            signed_in: false,
            service: "whalerein_cloud".into(),
            device_access: "sign_in_required".into(),
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().auth, AuthState::SignedOut);

        // Even before device_access transitions, a signed-out cloud instance
        // must not enter Paired from stale local host records.
        store.apply(ShellStatus {
            paired: true,
            signed_in: false,
            service: "whalerein_cloud".into(),
            device_access: "ready".into(),
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().auth, AuthState::SignedOut);

        // Standalone has no cloud account, so local pairing remains Paired.
        store.apply(ShellStatus {
            paired: true,
            signed_in: false,
            service: "standalone".into(),
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().auth, AuthState::Paired);
    }

    #[test]
    fn active_host_survives_a_refresh_and_rejects_unknown_ids() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true), host("b", true)],
            ..ShellStatus::default()
        });
        store.set_active_host(Some("b".into()));
        assert_eq!(store.snapshot().active_host.as_deref(), Some("b"));
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true), host("b", false)],
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().active_host.as_deref(), Some("b"));
        store.set_active_host(Some("missing".into()));
        assert_eq!(store.snapshot().active_host.as_deref(), Some("b"));
    }

    #[test]
    fn default_host_seeds_the_active_host_and_is_exposed() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true), host("b", true)],
            default_host: Some("b".into()),
            ..ShellStatus::default()
        });
        let snapshot = store.snapshot();
        assert_eq!(snapshot.default_host.as_deref(), Some("b"));
        assert_eq!(snapshot.active_host.as_deref(), Some("b"));
    }

    #[test]
    fn a_connection_transition_updates_the_host_row() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true)],
            ..ShellStatus::default()
        });
        store.apply_connection(ConnectionSnapshot {
            host_id: "a".into(),
            state: ConnectionState::Offline,
            code: Some("host_offline".into()),
            since_unix_ms: 42,
        });
        store.apply_connection(ConnectionSnapshot {
            host_id: "missing".into(),
            state: ConnectionState::Connected,
            code: None,
            since_unix_ms: 43,
        });
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.hosts[0].connection_state.as_deref(),
            Some("offline")
        );
        assert_eq!(
            snapshot.hosts[0].connection_code.as_deref(),
            Some("host_offline")
        );
        assert_eq!(snapshot.hosts[0].connection_since_unix_ms, 42);
        assert_eq!(snapshot.hosts.len(), 1);
    }

    #[test]
    fn identity_reset_clears_hosts_and_default() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true)],
            default_host: Some("a".into()),
            ..ShellStatus::default()
        });
        store.reset_identity();
        let snapshot = store.snapshot();
        assert_eq!(snapshot.auth, AuthState::SignedOut);
        assert!(snapshot.hosts.is_empty());
        assert!(snapshot.default_host.is_none());
        assert!(snapshot.active_host.is_none());
    }

    #[test]
    fn identity_reset_clears_operation_journals_and_access_state() {
        let mut store = ShellStore::default();
        store.apply_retained_operations(RetainedOperations {
            retained: vec![operation("send-a", "send")],
            pending: vec![operation("pair", "pairing")],
        });
        store.set_last_revocation(Some("revoked".into()));
        store.remote_signout_pending = true;
        store.device_access = "granted".into();
        store.account_state = "signed_in".into();

        store.reset_identity();

        let snapshot = store.snapshot();
        assert!(snapshot.retained_operations.is_empty());
        assert!(snapshot.pending_operations.is_empty());
        assert!(snapshot.last_revocation_state.is_none());
        assert!(!snapshot.remote_signout_pending);
        assert!(snapshot.device_access.is_empty());
        assert!(snapshot.account_state.is_empty());
    }

    #[test]
    fn a_shell_refresh_merges_the_cloud_account_without_dropping_the_directory() {
        use crate::app_state::snapshot::{
            CloudAccountProfile, CloudDirectoryHostEntry, CloudSnapshot,
        };

        let mut store = ShellStore::default();
        store.apply_seed(ShellStatus {
            cloud: CloudSnapshot {
                account: Some(CloudAccountProfile {
                    account_id: "a".into(),
                    email: "a@example.test".into(),
                    issuer: "issuer".into(),
                    subject: "subject".into(),
                    workspace_id: "workspace".into(),
                }),
                current_session_id: Some("session".into()),
                directory: vec![CloudDirectoryHostEntry {
                    host_id: "host".into(),
                    display_name: "Host".into(),
                    agent_count: 0,
                    connected_clients: 0,
                    summary_observed_at_unix_ms: 0,
                    summary_stale: false,
                    enrolled: true,
                    online: true,
                    presence: "online".into(),
                    observation: "observed".into(),
                    enrollment_state: "enrolled".into(),
                    pairing_eligible: false,
                    device_access: "granted".into(),
                }],
                ..CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().cloud.directory.len(), 1);

        store.apply(ShellStatus {
            cloud: CloudSnapshot {
                logout_pending: true,
                ..CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        let cloud = store.snapshot().cloud;
        assert!(cloud.account.is_none());
        assert!(cloud.logout_pending);
        assert_eq!(cloud.directory.len(), 1);
    }

    #[test]
    fn failures_and_loads_are_visible() {
        let mut store = ShellStore::default();
        store.begin_load();
        assert!(store.snapshot().loading);
        store.fail(AppError::from_code("host_offline"));
        let snapshot = store.snapshot();
        assert!(!snapshot.loading);
        assert_eq!(snapshot.error.expect("error").code.as_str(), "host_offline");
    }
}
