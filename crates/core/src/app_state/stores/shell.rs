//! Shell store: pairing/account state, Host list, active Host and recovery.

use std::collections::{HashMap, HashSet};

use crate::api::{ConnectionSnapshot, HostInfo};

use crate::app_state::activity::MAX_PENDING_ALERTS;
use crate::app_state::backend::{RetainedOperation, RetainedOperations, ShellStatus};
use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    AccessState, ActivityProjection, AppCachedMessageEvidence, AppMessageRead, AppPairingOutcome,
    AppPairingPrompt, AppRetainedOperation, AuthState, CloudDirectoryHostEntry, CloudHostAccess,
    CloudHostDisplayState, CloudLandingAction, HostConnectionState, HostRow, InstanceAccountState,
    InstanceDeviceAccess, InstanceServiceKind, LastSessionRef, PushSnapshot, RecoverySignal,
    RetainedOperationKind, SessionAlertEvent, SessionRef, ShellLandingState, ShellSnapshot,
};
use crate::app_state::stores::cloud::CloudStore;
use crate::app_state::stores::conversation::command_view;
use crate::app_state::stores::op_fence::{OpFence, OpToken};
use crate::app_state::stores::pairing::PairingStore;

/// Non-identity environment and config metadata that survives forget/revoke.
#[derive(Default)]
struct ShellEnv {
    service: String,
    config_path: String,
    data_dir: String,
    testing_environment: Option<String>,
    instance_id: Option<String>,
}

/// Identity-scoped shell state. Dropped atomically on `reset_identity`.
#[derive(Default)]
struct ShellIdentity {
    auth: AuthState,
    access: AccessState,
    hosts: Vec<HostRow>,
    active_host: Option<String>,
    default_host: Option<String>,
    default_host_reset_reason: Option<String>,
    last_session: Option<LastSessionRef>,
    /// Policy A slot: the last session Core projects as the direct cold-launch
    /// target while it is still running or needs confirmation. Reconciled from
    /// the session list by [`crate::app_state::stores::AppState::reconcile_landing`];
    /// never derived by the shell.
    landing_session: Option<SessionRef>,
    connections: HashMap<String, ConnectionSnapshot>,
    loading: bool,
    error: Option<AppError>,
    recovery: Vec<RecoverySignal>,
    account_state: String,
    remote_signout_pending: bool,
    device_access: String,
    last_revocation_state: Option<String>,
    /// Number of authoritative shell loads applied for this identity. Distinguishes
    /// "a newer authoritative projection landed" from an unrelated revision bump
    /// (for example a recorded access failure) in the cache-first commit fence.
    authoritative_loads: u64,
    /// Monotone count of terminal access failures recorded for this identity.
    ///
    /// An authoritative load may only recover a failure when no failure landed
    /// after the instant its caller observed; see
    /// [`ShellStore::record_access_failure`].
    access_failure_seq: u64,
    retained_operations: Vec<AppRetainedOperation>,
    pending_operations: Vec<AppRetainedOperation>,
    cached_message: Option<AppCachedMessageEvidence>,
    last_read_message: Option<AppMessageRead>,
    /// Pending activity reminders, oldest first, bounded to
    /// [`MAX_PENDING_ALERTS`]. Identity-scoped so an identity reset clears them.
    session_alerts: Vec<SessionAlertEvent>,
    /// Shell-wide focused session activity, surviving conversation close.
    active_activity: Option<ActivityProjection>,
    /// Remote push and Live Activity registration projection.
    push: PushSnapshot,
    cloud: CloudStore,
    pairing: PairingStore,
}

#[derive(Default)]
pub(crate) struct ShellStore {
    revision: u64,
    /// Fences asynchronous shell reads against newer reads and identity resets.
    load: OpFence,
    /// Monotonic generation fencing async push sync responses against newer
    /// mutations, sign-outs, and late coalesced duplicates.
    push_generation: u64,
    /// Generation that has already observed a settled (`!sync_pending`) push
    /// projection, so a late coalesced duplicate for that exact generation
    /// cannot regress it back to `sync_pending = true` without blocking an
    /// initial `sync_pending = true` read on generation 0.
    push_settled_generation: Option<u64>,
    env: ShellEnv,
    identity: ShellIdentity,
}

impl ShellStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn cloud_account_key(&self) -> Option<(String, String)> {
        self.identity.cloud.account_key()
    }

    pub(crate) fn cloud_device_is_current(&self, client_id: &str) -> bool {
        self.identity.cloud.device_is_current(client_id)
    }

    /// Account identity of the retained signed-out review state, when it
    /// belongs to a specific past account.
    pub(crate) fn cloud_review_account_key(&self) -> Option<(String, String)> {
        self.identity.cloud.review_account_key()
    }

    pub(crate) fn cloud_account_generation(&self) -> u64 {
        self.identity.cloud.account_generation()
    }

    pub(crate) fn cloud_has_seen_account(&self) -> bool {
        self.identity.cloud.has_seen_account()
    }

    pub(crate) fn cloud_has_auth_attempt(&self) -> bool {
        self.identity.cloud.has_auth_attempt()
    }

    pub(crate) fn cloud_auth_result_applies(&self, generation: u64) -> bool {
        self.identity.cloud.auth_result_applies(generation)
    }

    /// Start the held device-quota connect retry, returning its computer.
    ///
    /// The Cloud store owns the generation fence; this is the shell-level entry
    /// point the Cloud controller uses after a confirmed device removal.
    pub(crate) fn cloud_begin_removal_retry(&mut self) -> Option<String> {
        let started = self.identity.cloud.begin_removal_retry();
        if started.is_some() {
            // The `Connecting` projection must publish before the retry awaits.
            self.bump();
        }
        started
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    /// Current Core-owned access lifecycle state.
    pub(crate) fn access(&self) -> &AccessState {
        &self.identity.access
    }

    /// Set the access lifecycle state, bumping only on an actual change.
    pub(crate) fn set_access(&mut self, access: AccessState) {
        if self.identity.access != access {
            self.identity.access = access;
            self.bump();
        }
    }

    /// Clear a retained revocation or upgrade state after authoritative
    /// recovery, bumping only when there was something to clear.
    pub(crate) fn clear_access(&mut self) {
        self.set_access(AccessState::None);
    }

    /// Record a terminal access failure.
    ///
    /// The failure advances a monotone sequence. An authoritative shell load may
    /// only *recover* (clear) a retained failure when no failure landed after the
    /// instant its caller observed: otherwise last-commit-wins would let a shell
    /// read that predates the evidence erase a revocation proven by a concurrent
    /// background branch. A load that starts later observes the new sequence and
    /// recovers normally.
    pub(crate) fn record_access_failure(&mut self, access: AccessState) {
        self.set_access(access);
        self.identity.access_failure_seq = self.identity.access_failure_seq.wrapping_add(1);
        self.bump();
    }

    /// Sequence of recorded terminal access failures for this identity.
    pub(crate) fn access_failure_seq(&self) -> u64 {
        self.identity.access_failure_seq
    }

    /// Whether an authoritative load may recover a retained access failure.
    ///
    /// `recovery_floor` is the failure sequence observed by the caller before the
    /// load (or, for a Bootstrap control pass, before that cold start began).
    /// Recovery is allowed only when no failure has been recorded since.
    pub(crate) fn access_recovery_allowed(&self, recovery_floor: u64) -> bool {
        self.identity.access_failure_seq == recovery_floor
    }

    pub(crate) fn snapshot(&self) -> ShellSnapshot {
        let id = &self.identity;
        let hosts: Vec<HostRow> = id.hosts.iter().map(|host| self.host_view(host)).collect();
        // Cloud rows need this device's Host connection overlay for their
        // display state, online signal, and removal affordance. Resolve it once
        // here, where both projections are available, so shells render the
        // projected entry without joining `ShellSnapshot.hosts`.
        let mut cloud = id.cloud.snapshot();
        for entry in &mut cloud.directory {
            let host = hosts.iter().find(|row| row.host_id == entry.host_id);
            Self::project_cloud_row(entry, host);
        }
        // `CloudStore::snapshot` classifies landing from raw Cloud presence
        // before the Host overlay is available. Recompute it over the
        // projected rows so `landing` never opens/auto-connects a host that
        // this snapshot paints as offline, errored, or mid-connect.
        cloud.landing = CloudLandingAction::classify_projected(&cloud.directory);
        ShellSnapshot {
            revision: self.revision,
            auth: id.auth,
            access: self.access().clone(),
            hosts,
            active_host: id.active_host.clone(),
            default_host: id.default_host.clone(),
            default_host_reset_reason: id.default_host_reset_reason.clone(),
            last_session: id.last_session.clone(),
            landing: self.landing(),
            loading: id.loading,
            error: id.error.clone(),
            recovery: id.recovery.clone(),
            service: self.env.service.clone(),
            service_kind: InstanceServiceKind::from_wire(&self.env.service),
            config_path: self.env.config_path.clone(),
            data_dir: self.env.data_dir.clone(),
            testing_environment: self.env.testing_environment.clone(),
            instance_id: self.env.instance_id.clone(),
            account_state: id.account_state.clone(),
            account_phase: InstanceAccountState::from_wire(&id.account_state),
            remote_signout_pending: id.remote_signout_pending,
            device_access: id.device_access.clone(),
            device_access_state: InstanceDeviceAccess::from_wire(&id.device_access),
            last_revocation_state: id.last_revocation_state.clone(),
            cloud,
            pairing: id.pairing.snapshot(),
            retained_operations: id.retained_operations.clone(),
            pending_operations: id.pending_operations.clone(),
            cached_message: id.cached_message.clone(),
            last_read_message: id.last_read_message.clone(),
            session_alerts: id.session_alerts.clone(),
            active_activity: id.active_activity.clone(),
            push: id.push.clone(),
        }
    }

    /// Resolve one Cloud directory row's display state, online signal, and
    /// removal affordance against this device's own Host projection.
    ///
    /// Cloud presence is authoritative only until this device has a connection
    /// snapshot for the Host; from then on the connection wins, so a computer
    /// this device cannot reach is never displayed online and stays removable.
    /// This applies to both `Authorized` and pairing-eligible rows. A disabled
    /// enrollment or unusable grant is always `Unavailable`.
    fn project_cloud_row(entry: &mut CloudDirectoryHostEntry, host: Option<&HostRow>) {
        let fallback_state = |online: bool| {
            if online {
                CloudHostDisplayState::Online
            } else {
                CloudHostDisplayState::Offline
            }
        };
        let display_state = match entry.access {
            CloudHostAccess::Unavailable => CloudHostDisplayState::Unavailable,
            // Cloud presence is the fallback for both actionable access kinds
            // until this device has a real Host connection snapshot; after
            // that the local connection (online, error, connecting, offline)
            // wins so an eligible row the monitor reports revoked/offline is
            // not painted or auto-connected as online from stale Cloud data.
            CloudHostAccess::Eligible { online } | CloudHostAccess::Authorized { online } => {
                match host {
                    None => fallback_state(online),
                    Some(row)
                        if row.connection == HostConnectionState::NeverOpened
                            && row.connection_code.is_none() =>
                    {
                        fallback_state(online)
                    }
                    Some(row) => {
                        if let Some(code) = row.connection_code.as_deref().filter(|c| !c.is_empty())
                        {
                            CloudHostDisplayState::ConnectionError {
                                code: code.to_ascii_lowercase(),
                            }
                        } else {
                            match row.connection {
                                HostConnectionState::Connected => CloudHostDisplayState::Online,
                                HostConnectionState::NeverOpened
                                | HostConnectionState::Connecting => {
                                    CloudHostDisplayState::Connecting
                                }
                                HostConnectionState::Reconnecting => {
                                    CloudHostDisplayState::Reconnecting
                                }
                                HostConnectionState::Revoked => {
                                    CloudHostDisplayState::ConnectionError {
                                        code: "revoked".to_owned(),
                                    }
                                }
                                HostConnectionState::Disconnected
                                | HostConnectionState::Offline => CloudHostDisplayState::Offline,
                            }
                        }
                    }
                }
            }
        };
        let displayed_online = display_state == CloudHostDisplayState::Online;
        entry.display_state = display_state;
        entry.displayed_online = displayed_online;
        entry.can_remove = !displayed_online;
    }

    /// Project one Host row with the monitor's current connection overlay.
    ///
    /// `snapshot` renders every Host this way; sibling stores that join one
    /// Host's reachability read the same projection instead of re-applying the
    /// overlay themselves.
    fn host_view(&self, host: &HostRow) -> HostRow {
        let mut row = host.clone();
        if let Some(connection) = self.identity.connections.get(&host.host_id) {
            row.connection_state = Some(connection.state.as_str().to_owned());
            row.connection = HostConnectionState::from_runtime(connection.state);
            row.connection_code = connection.code.clone();
            row.authority_lost = connection
                .code
                .as_deref()
                .is_some_and(is_terminal_authority_code);
            row.connection_since_unix_ms = connection.since_unix_ms;
        }
        row
    }

    /// One Host row with its current connection overlay, for sibling-store
    /// display joins. `None` when this identity does not know the Host.
    pub(crate) fn host_row(&self, host_id: &str) -> Option<HostRow> {
        self.identity
            .hosts
            .iter()
            .find(|host| host.host_id == host_id)
            .map(|host| self.host_view(host))
    }

    /// Core's single answer for the shell root business state.
    ///
    /// Order: a terminal access failure wins, then the "no local projection yet"
    /// restoring state, then the paired landing (with Core's active Host and
    /// Policy A session), then signed-in and unpaired.
    fn landing(&self) -> ShellLandingState {
        let id = &self.identity;
        match &id.access {
            AccessState::Revoked => return ShellLandingState::Revoked,
            AccessState::UpgradeRequired(error) => {
                return ShellLandingState::UpgradeRequired {
                    error: error.clone(),
                }
            }
            AccessState::None => {}
        }
        // Restoring only while there is genuinely no local projection: no Hosts,
        // no retained last session and a first authoritative load in flight.
        if id.loading && id.hosts.is_empty() && id.last_session.is_none() {
            return ShellLandingState::Restoring;
        }
        let active_host = id
            .active_host
            .as_deref()
            .filter(|active| id.hosts.iter().any(|host| host.host_id == *active));
        if id.auth == AuthState::Paired {
            if let Some(active) = active_host {
                return ShellLandingState::Paired {
                    active_host_id: active.to_owned(),
                    landing_session: id.landing_session.clone(),
                };
            }
            // Paired without a usable active Host is the unpaired root: the
            // shell offers the pairing entry surfaces.
            return ShellLandingState::Unpaired;
        }
        if id.auth == AuthState::SignedIn {
            return ShellLandingState::SignedIn;
        }
        ShellLandingState::Unpaired
    }

    /// Advance the push projection generation for a new desired-state write.
    pub(crate) fn next_push_generation(&mut self) -> u64 {
        self.push_generation = self.push_generation.wrapping_add(1);
        self.push_generation
    }

    /// Current push projection generation for read-only/retry reconciliations.
    pub(crate) fn current_push_generation(&self) -> u64 {
        self.push_generation
    }

    /// Reset the remote push projection (e.g. on sign-out) and advance its
    /// generation so any pre-reset in-flight push sync cannot resurrect it.
    pub(crate) fn reset_push(&mut self) {
        self.push_generation = self.push_generation.wrapping_add(1);
        self.push_settled_generation = None;
        self.apply_push(PushSnapshot::default());
    }

    /// Replace the remote push projection only when the response belongs to the
    /// latest generation and does not regress an already-settled same-generation
    /// projection back to `sync_pending` (e.g. from a late coalesced duplicate).
    pub(crate) fn apply_push_for_generation(&mut self, generation: u64, push: PushSnapshot) {
        if generation < self.push_generation {
            return;
        }
        if self.push_settled_generation == Some(generation)
            && push.sync_pending
            && push.last_error_code.is_none()
        {
            return;
        }
        if generation > self.push_generation {
            self.push_generation = generation;
        }
        if !push.sync_pending {
            self.push_settled_generation = Some(generation);
        }
        self.apply_push(push);
    }

    /// Replace the remote push projection with an action result.
    pub(crate) fn apply_push(&mut self, push: PushSnapshot) {
        if self.identity.push == push {
            return;
        }
        self.identity.push = push;
        self.bump();
    }

    /// Replace both local journal projections.
    pub(crate) fn apply_retained_operations(&mut self, operations: RetainedOperations) {
        self.identity.retained_operations =
            operations.retained.iter().map(retained_operation).collect();
        self.identity
            .retained_operations
            .sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        self.identity.pending_operations =
            operations.pending.iter().map(retained_operation).collect();
        self.identity
            .pending_operations
            .sort_by(|left, right| left.operation_id.cmp(&right.operation_id));
        self.bump();
    }

    /// Replace one projected operation in its journal list.
    pub(crate) fn apply_operation(&mut self, view: AppRetainedOperation) {
        let list = if view.kind == "send" {
            &mut self.identity.retained_operations
        } else {
            &mut self.identity.pending_operations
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
        self.identity.cached_message = Some(evidence);
        self.bump();
    }

    /// Record the latest exact history read.
    pub(crate) fn apply_message_read(&mut self, read: AppMessageRead) {
        self.identity.last_read_message = Some(read);
        self.bump();
    }

    /// Apply one recovered control or pairing operation in place.
    pub(crate) fn apply_recovered_operation(&mut self, operation: RetainedOperation) {
        self.apply_operation(retained_operation(&operation));
    }

    pub(crate) fn begin_load(&mut self) -> OpToken {
        let token = self.load.begin();
        self.identity.loading = true;
        self.identity.error = None;
        self.bump();
        token
    }

    pub(crate) fn apply_load(&mut self, token: OpToken, status: ShellStatus) -> bool {
        if !self.load.accepts(token) {
            return false;
        }
        self.apply(status);
        self.identity.authoritative_loads = self.identity.authoritative_loads.wrapping_add(1);
        true
    }

    /// Number of authoritative shell loads applied for this identity.
    pub(crate) fn authoritative_load_count(&self) -> u64 {
        self.identity.authoritative_loads
    }

    pub(crate) fn load_accepts(&self, token: OpToken) -> bool {
        self.load.accepts(token)
    }

    pub(crate) fn fail_load(&mut self, token: OpToken, error: AppError) {
        if !self.load.accepts(token) {
            return;
        }
        self.fail(error);
    }

    /// Clear the pending indicator for a load whose result was fenced out.
    ///
    /// The result is neither applied nor reported as an error: a newer load or
    /// a concurrent account transition already owns the shell projection.
    pub(crate) fn abandon_load(&mut self, token: OpToken) {
        if !self.load.accepts(token) {
            return;
        }
        if self.identity.loading {
            self.identity.loading = false;
            self.bump();
        }
    }

    pub(crate) fn apply(&mut self, status: ShellStatus) {
        let id = &mut self.identity;
        id.loading = false;
        id.error = None;
        let cloud_signed_out = (status.service == "whalerein_cloud" && !status.signed_in)
            || status.device_access == "sign_in_required";
        id.auth = if status.paired && !cloud_signed_out {
            AuthState::Paired
        } else if status.signed_in {
            AuthState::SignedIn
        } else {
            AuthState::SignedOut
        };
        let previous_names: HashMap<String, String> = id
            .hosts
            .iter()
            .filter(|host| {
                !host.display_name.trim().is_empty() && host.display_name != host.host_id
            })
            .map(|host| (host.host_id.clone(), host.display_name.clone()))
            .collect();
        let previous_provenance: HashMap<String, (bool, bool)> = id
            .hosts
            .iter()
            .map(|host| {
                (
                    host.host_id.clone(),
                    (host.paired_locally, host.in_cloud_directory),
                )
            })
            .collect();
        let prev_generation = id.cloud.account_generation();
        let prev_directory = id.cloud.snapshot().directory;
        let incoming_directory = status.cloud.directory.clone();
        id.cloud.apply_shell(status.cloud);
        let account_changed = id.cloud.account_generation() != prev_generation;
        let retained_prev = if account_changed {
            &[][..]
        } else {
            prev_directory.as_slice()
        };
        let mut directory_names: HashMap<&str, &str> = HashMap::new();
        let mut directory_ids: HashSet<&str> = HashSet::new();
        for entry in incoming_directory.iter().chain(retained_prev.iter()) {
            directory_ids.insert(entry.host_id.as_str());
            if !entry.display_name.trim().is_empty() {
                directory_names
                    .entry(entry.host_id.as_str())
                    .or_insert(entry.display_name.as_str());
            }
        }
        let is_cloud_service = status.service == "whalerein_cloud";
        // A Standalone Access origin is a property of one instance profile, so
        // every Host row in that instance shares it. A Cloud instance never
        // exposes the field even if a stale profile value reached the backend.
        let access_origin = if is_cloud_service {
            None
        } else {
            status.access_origin.clone()
        };
        id.hosts = status
            .hosts
            .iter()
            .map(|host| {
                let fallback = previous_names
                    .get(&host.host_id)
                    .map(String::as_str)
                    .or_else(|| directory_names.get(host.host_id.as_str()).copied());
                let prev = previous_provenance.get(&host.host_id).copied();
                let (paired_locally, in_cloud_directory) = if is_cloud_service {
                    (prev.is_some_and(|p| p.0), true)
                } else {
                    (
                        true,
                        directory_ids.contains(host.host_id.as_str())
                            || (!account_changed && prev.is_some_and(|p| p.1)),
                    )
                };
                host_row(
                    host,
                    fallback,
                    paired_locally,
                    in_cloud_directory,
                    access_origin.as_deref(),
                )
            })
            .collect::<Vec<HostRow>>();
        // Merge connection snapshots rather than blindly replacing `id.connections`:
        // during a concurrent cold-start bootstrap, `load_shell_with` can sample
        // `Connecting` (or empty) before `start_host_monitor` delivers `Connected`.
        // Replacing the map outright would regress a live `Connected` state back
        // to `Connecting` with no further transition event to recover it.
        if account_changed {
            let present: HashSet<&str> =
                id.hosts.iter().map(|host| host.host_id.as_str()).collect();
            id.connections = status
                .connections
                .into_iter()
                .filter(|connection| present.contains(connection.host_id.as_str()))
                .map(|connection| (connection.host_id.clone(), connection))
                .collect();
        } else {
            let present: HashSet<&str> =
                id.hosts.iter().map(|host| host.host_id.as_str()).collect();
            id.connections
                .retain(|host_id, _| present.contains(host_id.as_str()));
            for connection in status.connections {
                if !present.contains(connection.host_id.as_str()) {
                    continue;
                }
                match id.connections.get(&connection.host_id) {
                    None => {
                        id.connections
                            .insert(connection.host_id.clone(), connection);
                    }
                    Some(existing) if connection.since_unix_ms > existing.since_unix_ms => {
                        id.connections
                            .insert(connection.host_id.clone(), connection);
                    }
                    Some(_) => {}
                }
            }
        }
        if status.default_host.is_some() {
            id.default_host_reset_reason = None;
        }
        id.default_host = status.default_host;
        id.last_session = status.last_session;
        let still_present = id
            .active_host
            .as_deref()
            .is_some_and(|active| id.hosts.iter().any(|host| host.host_id == active));
        if !still_present {
            id.active_host = select_active_host(
                &id.hosts,
                |row| row.host_id.clone(),
                |row| row.online,
                id.last_session
                    .as_ref()
                    .map(|session| session.host_id.as_str()),
                id.default_host.as_deref(),
            );
        }
        id.recovery = status.recovery;
        id.account_state = status.account_state;
        id.remote_signout_pending = status.remote_signout_pending;
        id.device_access = status.device_access;
        if id.push != status.push {
            id.push = status.push;
        }
        self.env.service = status.service;
        self.env.config_path = status.config_path;
        self.env.data_dir = status.data_dir;
        self.env.testing_environment = status.testing_environment;
        self.env.instance_id = status.instance_id;
        self.bump();
    }

    /// Seed the shell (including the complete Cloud projection) from a
    /// deterministic scenario before the first dispatch.
    pub(crate) fn apply_seed(&mut self, status: ShellStatus) {
        let cloud = status.cloud.clone();
        self.apply(status);
        self.identity.cloud.replace(cloud);
        self.bump();
    }

    /// Publish the cache-derived shell projection.
    ///
    /// A cold start reads local config, the account store and the Host cache
    /// before any network read. That projection owns Hosts, auth, provenance,
    /// the default/active/last-session pointers and connection snapshots, but it
    /// is never authoritative: it must not touch `access`, `loading`, `error` or
    /// `device_access`. Routing it through `apply_load` would run
    /// `AppState::apply_shell_load`'s `recovers_access` rule and silently clear a
    /// retained `Revoked` state before the control plane has answered.
    pub(crate) fn apply_cache_first(&mut self, status: ShellStatus) {
        let access = self.identity.access.clone();
        let loading = self.identity.loading;
        let error = self.identity.error.clone();
        let device_access = std::mem::take(&mut self.identity.device_access);
        // The Host rows, auth derivation, provenance merge and Cloud account
        // fields all come from the same shell status; reuse that one merge
        // path, then restore the fields only an authoritative load may change.
        self.apply(status);
        self.identity.access = access;
        self.identity.loading = loading;
        self.identity.error = error;
        self.identity.device_access = device_access;
    }

    pub(crate) fn fail(&mut self, error: AppError) {
        self.identity.loading = false;
        self.identity.error = Some(error);
        self.bump();
    }

    pub(crate) fn set_active_host(&mut self, host_id: Option<String>) {
        let next = match host_id {
            Some(host) if self.identity.hosts.iter().any(|row| row.host_id == host) => Some(host),
            Some(_) => return,
            None => None,
        };
        if next != self.identity.active_host {
            self.identity.active_host = next;
            self.bump();
        }
    }

    /// Clear the active Host only when the disconnected Host owned it.
    pub(crate) fn disconnect_host(&mut self, host_id: &str) {
        if self.identity.active_host.as_deref() == Some(host_id) {
            self.identity.active_host = None;
            self.bump();
        }
    }

    pub(crate) fn set_default_host(&mut self, host_id: Option<String>) {
        if host_id != self.identity.default_host
            || (host_id.is_some() && self.identity.default_host_reset_reason.is_some())
        {
            if host_id.is_some() {
                self.identity.default_host_reset_reason = None;
            }
            self.identity.default_host = host_id;
            self.bump();
        }
    }

    /// Drop one Host row and every routing slot that referenced it.
    ///
    /// Applied right after a successful per-Host removal so the projection no
    /// longer shows the Host even while the reload is offline. The next
    /// authoritative shell load is still applied normally.
    pub(crate) fn remove_host(&mut self, host_id: &str) {
        let previous_len = self.identity.hosts.len();
        self.identity.hosts.retain(|host| host.host_id != host_id);
        self.identity.connections.remove(host_id);
        if self.identity.default_host.as_deref() == Some(host_id) {
            self.identity.default_host = None;
            self.identity.default_host_reset_reason = Some("host_removed".to_owned());
        }
        if self
            .identity
            .last_session
            .as_ref()
            .is_some_and(|session| session.host_id == host_id)
        {
            self.identity.last_session = None;
        }
        if self.identity.active_host.as_deref() == Some(host_id) {
            self.identity.active_host = select_active_host(
                &self.identity.hosts,
                |row| row.host_id.clone(),
                |row| row.online,
                self.identity
                    .last_session
                    .as_ref()
                    .map(|session| session.host_id.as_str()),
                self.identity.default_host.as_deref(),
            );
        }
        if self.identity.hosts.len() != previous_len {
            self.bump();
        }
    }

    /// Project the conversation Core persisted for cold-launch routing.
    pub(crate) fn set_last_session(&mut self, session: Option<LastSessionRef>) {
        if session != self.identity.last_session {
            self.identity.last_session = session;
            self.bump();
        }
    }

    /// The persisted last session, for sibling display projections.
    pub(crate) fn last_session(&self) -> Option<&LastSessionRef> {
        self.identity.last_session.as_ref()
    }

    /// Core's single active Host answer for the current identity.
    pub(crate) fn active_host_id(&self) -> Option<&str> {
        self.identity.active_host.as_deref().filter(|active| {
            self.identity
                .hosts
                .iter()
                .any(|host| host.host_id == *active)
        })
    }

    /// The retained last session, when it belongs to Core's active Host.
    ///
    /// Policy A may only project this session: a last session from another Host
    /// would open a conversation on a Host the shell is not showing.
    pub(crate) fn landing_candidate(&self) -> Option<SessionRef> {
        let last = self.identity.last_session.as_ref()?;
        let active = self.active_host_id()?;
        (last.host_id == active)
            .then(|| SessionRef::new(last.host_id.clone(), last.session_id.clone()))
    }

    /// Publish the reconciled Policy A landing session.
    ///
    /// Bumps only on an actual change so an unrelated session-list refresh does
    /// not republish the shell projection.
    pub(crate) fn set_landing_session(&mut self, session: Option<SessionRef>) {
        if session != self.identity.landing_session {
            self.identity.landing_session = session;
            self.bump();
        }
    }

    /// Apply one authoritative connection transition, returning the previous
    /// connection state for this Host when one was already observed.
    pub(crate) fn apply_connection(
        &mut self,
        snapshot: ConnectionSnapshot,
    ) -> Option<crate::api::ConnectionState> {
        let known = self
            .identity
            .hosts
            .iter()
            .any(|host| host.host_id == snapshot.host_id);
        if !known {
            return None;
        }
        let previous = self
            .identity
            .connections
            .insert(snapshot.host_id.clone(), snapshot)
            .map(|old| old.state);
        self.bump();
        previous
    }

    /// Whether the last observed connection for `host_id` carries a terminal
    /// authority-loss code.
    ///
    /// Matches the `authority_lost` bit the snapshot projects, so the controller
    /// can detect the false -> true transition the shell no longer watches.
    pub(crate) fn host_authority_lost(&self, host_id: &str) -> bool {
        self.identity
            .connections
            .get(host_id)
            .and_then(|connection| connection.code.as_deref())
            .is_some_and(is_terminal_authority_code)
    }

    pub(crate) fn set_last_revocation(&mut self, state: Option<String>) {
        if state != self.identity.last_revocation_state {
            self.identity.last_revocation_state = state.clone();
            self.identity.cloud.set_last_revocation(state);
            self.bump();
        }
    }

    /// Mutate the Cloud projection and publish the shell store in one step.
    ///
    /// Cloud is a section of the shell snapshot, so every Cloud transition
    /// bumps the shell revision the observers compare.
    pub(crate) fn cloud_mutate<T>(&mut self, change: impl FnOnce(&mut CloudStore) -> T) -> T {
        let out = change(&mut self.identity.cloud);
        let dir_entries: HashMap<String, String> = self
            .identity
            .cloud
            .directory_entries()
            .iter()
            .map(|entry| (entry.host_id.clone(), entry.display_name.clone()))
            .collect();
        if !dir_entries.is_empty() {
            for row in &mut self.identity.hosts {
                if let Some(name) = dir_entries.get(&row.host_id) {
                    row.in_cloud_directory = true;
                    if !name.trim().is_empty()
                        && (row.display_name.trim().is_empty() || row.display_name == row.host_id)
                    {
                        row.display_name = name.clone();
                    }
                }
            }
        }
        self.bump();
        out
    }

    /// Return the Host IDs currently known only through the Cloud account
    /// (not locally paired). Used when a shell status replaces the account.
    pub(crate) fn cloud_only_host_ids(&self) -> Vec<String> {
        self.identity
            .hosts
            .iter()
            .filter(|host| !host.paired_locally)
            .map(|host| host.host_id.clone())
            .collect()
    }

    pub(crate) fn host_ids(&self) -> Vec<String> {
        self.identity
            .hosts
            .iter()
            .map(|host| host.host_id.clone())
            .collect()
    }

    pub(crate) fn has_host(&self, host_id: &str) -> bool {
        self.identity
            .hosts
            .iter()
            .any(|host| host.host_id == host_id)
    }

    /// One authorized Host row, when this identity knows it.
    pub(crate) fn host(&self, host_id: &str) -> Option<&HostRow> {
        self.identity
            .hosts
            .iter()
            .find(|host| host.host_id == host_id)
    }

    /// Pending activity reminders, oldest first.
    pub(crate) fn session_alerts(&self) -> &[SessionAlertEvent] {
        &self.identity.session_alerts
    }

    /// Replace the pending reminders, trimming the oldest beyond the bound.
    ///
    /// Returns `true` only when the projection changed so callers can keep the
    /// shell revision honest.
    pub(crate) fn replace_session_alerts(&mut self, mut next: Vec<SessionAlertEvent>) -> bool {
        if next.len() > MAX_PENDING_ALERTS {
            let excess = next.len() - MAX_PENDING_ALERTS;
            next.drain(..excess);
        }
        if next == self.identity.session_alerts {
            return false;
        }
        self.identity.session_alerts = next;
        self.bump();
        true
    }

    /// Shell-wide focused session activity, if any.
    pub(crate) fn active_activity(&self) -> Option<&ActivityProjection> {
        self.identity.active_activity.as_ref()
    }

    /// Replace the shell-wide focused session activity, bumping the shell
    /// revision only when the value actually changed.
    pub(crate) fn set_active_activity(&mut self, next: Option<ActivityProjection>) -> bool {
        if self.identity.active_activity == next {
            return false;
        }
        self.identity.active_activity = next;
        self.bump();
        true
    }

    /// Drop reminders and active activity belonging to removed Hosts.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) -> bool {
        if removed_hosts.is_empty() {
            return false;
        }
        let mut changed = false;
        let before = self.identity.session_alerts.len();
        self.identity
            .session_alerts
            .retain(|alert| !removed_hosts.contains(&alert.session.host_id));
        if self.identity.session_alerts.len() != before {
            changed = true;
        }
        if self
            .identity
            .active_activity
            .as_ref()
            .is_some_and(|activity| removed_hosts.contains(&activity.session.host_id))
        {
            self.identity.active_activity = None;
            changed = true;
        }
        if !changed {
            return false;
        }
        self.bump();
        true
    }

    /// Drop Cloud-derived provenance on every Host after an account change or
    /// sign-out, removing Hosts that are not paired locally.
    ///
    /// Returns the Host IDs removed so the sibling stores can clear only those
    /// Hosts' projections while keeping locally paired Hosts intact.
    pub(crate) fn clear_account_derived_hosts(&mut self) -> Vec<String> {
        let mut removed = Vec::new();
        let mut changed = false;
        self.identity.hosts.retain_mut(|host| {
            if host.in_cloud_directory {
                host.in_cloud_directory = false;
                changed = true;
            }
            if host.paired_locally {
                true
            } else {
                removed.push(host.host_id.clone());
                changed = true;
                false
            }
        });
        for host_id in &removed {
            if self.identity.connections.remove(host_id).is_some() {
                changed = true;
            }
        }
        if self
            .identity
            .default_host
            .as_ref()
            .is_some_and(|host| removed.contains(host))
        {
            self.identity.default_host = None;
            self.identity.default_host_reset_reason = Some("account_changed".to_owned());
            changed = true;
        }
        if self
            .identity
            .last_session
            .as_ref()
            .is_some_and(|session| removed.contains(&session.host_id))
        {
            self.identity.last_session = None;
            changed = true;
        }
        if self
            .identity
            .active_host
            .as_ref()
            .is_some_and(|host| removed.contains(host))
        {
            self.identity.active_host = select_active_host(
                &self.identity.hosts,
                |row| row.host_id.clone(),
                |row| row.online,
                self.identity
                    .last_session
                    .as_ref()
                    .map(|session| session.host_id.as_str()),
                self.identity.default_host.as_deref(),
            );
            changed = true;
        }
        if changed {
            self.bump();
        }
        removed
    }

    /// Start one pairing attempt and clear the previous terminal result.
    pub(crate) fn begin_pairing(&mut self) {
        self.identity.pairing.begin();
        self.bump();
    }

    /// Publish the confirmed Host prompt with its decision deadline.
    pub(crate) fn apply_pairing_prompt(&mut self, prompt: AppPairingPrompt) {
        self.identity.pairing.prompt(prompt);
        self.bump();
    }

    /// Apply the terminal result of the pairing attempt. A confirmed pairing
    /// is an authoritative recovery and clears a retained access failure.
    pub(crate) fn finish_pairing(&mut self, outcome: AppPairingOutcome) {
        let recovered = outcome.code.is_none();
        self.identity.pairing.finish(outcome);
        if recovered {
            self.identity.access = AccessState::None;
        }
        self.bump();
    }

    /// Clear cached connection snapshots for Hosts that are not paired locally,
    /// leaving locally paired Hosts untouched across Cloud session boundaries.
    pub(crate) fn clear_non_local_connections(&mut self) {
        let local_ids: HashSet<&str> = self
            .identity
            .hosts
            .iter()
            .filter(|host| host.paired_locally)
            .map(|host| host.host_id.as_str())
            .collect();
        let before = self.identity.connections.len();
        self.identity
            .connections
            .retain(|host_id, _| local_ids.contains(host_id.as_str()));
        if self.identity.connections.len() != before {
            self.bump();
        }
    }

    /// True when `last_session` belongs to a locally paired Host that survives
    /// Cloud sign-out.
    pub(crate) fn last_session_is_local(&self) -> bool {
        self.identity.last_session.as_ref().is_some_and(|session| {
            self.identity
                .hosts
                .iter()
                .any(|host| host.paired_locally && host.host_id == session.host_id)
        })
    }

    /// Reset the paired-Host view after forget/revoke succeeded.
    ///
    /// Forgetting or revoking a device retires its Host pairing, not the Cloud
    /// account: the account, its directory, app sessions and sign-in attempt
    /// are kept, with their generations, so the UI never reports a signed-out
    /// account that Core still holds and in-flight account reads still apply.
    pub(crate) fn reset_identity(&mut self) {
        self.load.invalidate();
        let previous = std::mem::take(&mut self.identity);
        let mut cloud = previous.cloud;
        cloud.reset_host_state();
        self.identity = ShellIdentity {
            auth: AuthState::SignedOut,
            account_state: previous.account_state,
            remote_signout_pending: previous.remote_signout_pending,
            cloud,
            ..ShellIdentity::default()
        };
        // Dropping the visible identity projection is not enough: an async
        // push response captured before Forget/Revoke must also be fenced from
        // resurrecting registration state on the cleared identity.
        self.reset_push();
        self.bump();
    }
}

/// Choose Core's active Host after a load or a Host removal.
///
/// Order (the caller keeps a still-valid current active Host before calling
/// this): the Host of the retained last session, then the configured default
/// Host, then the first online Host, then the first Host.
pub(crate) fn select_active_host<T>(
    hosts: &[T],
    host_id: impl Fn(&T) -> String,
    online: impl Fn(&T) -> bool,
    last_session_host: Option<&str>,
    default_host: Option<&str>,
) -> Option<String> {
    let valid = |candidate: &str| hosts.iter().any(|row| host_id(row) == candidate);
    last_session_host
        .filter(|host| valid(host))
        .or_else(|| default_host.filter(|host| valid(host)))
        .map(str::to_owned)
        .or_else(|| {
            hosts
                .iter()
                .find(|host| online(host))
                .or_else(|| hosts.first())
                .map(&host_id)
        })
}

fn retained_operation(operation: &RetainedOperation) -> AppRetainedOperation {
    AppRetainedOperation {
        operation_id: operation.operation_id.clone(),
        kind: operation.kind.clone(),
        operation_kind: RetainedOperationKind::from_wire(&operation.kind),
        host_id: operation.host_id.clone(),
        session_id: operation.session_id.clone(),
        status: operation.status.clone(),
        receipt: operation.receipt.as_ref().map(command_view),
        reply: None,
        content: None,
        read_error: None,
    }
}

fn host_row(
    host: &HostInfo,
    fallback_name: Option<&str>,
    paired_locally: bool,
    in_cloud_directory: bool,
    access_origin: Option<&str>,
) -> HostRow {
    let display_name = if !host.display_name.trim().is_empty() {
        host.display_name.clone()
    } else if let Some(name) = fallback_name.filter(|name| !name.trim().is_empty()) {
        name.to_owned()
    } else {
        host.host_id.clone()
    };
    HostRow {
        host_id: host.host_id.clone(),
        display_name,
        fingerprint: host.fingerprint.clone(),
        access_origin: access_origin.map(str::to_owned),
        online: host.online,
        protocol_version: host.protocol_version,
        agent_count: host.agent_count,
        summary_stale: host.summary_stale,
        connection_state: None,
        connection: HostConnectionState::NeverOpened,
        connection_code: None,
        authority_lost: false,
        connection_since_unix_ms: 0,
        paired_locally,
        in_cloud_directory,
    }
}

/// Wire codes that prove a Host connection's authority ended permanently for
/// the current pairing/session (as opposed to retryable disconnects such as
/// `host_offline`, `unavailable`, or `timeout`).
pub(crate) fn is_terminal_authority_code(code: &str) -> bool {
    matches!(
        code.to_ascii_lowercase().as_str(),
        "authority_closed" | "unauthorized" | "forbidden" | "revoked" | "not_paired"
    )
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
    fn resetting_the_identity_keeps_the_cloud_account_and_its_reads() {
        use crate::app_state::snapshot::{CloudDirectoryHostEntry, CloudSnapshot};

        let mut store = ShellStore::default();
        let mut account = crate::app_state::scenario::scenario_cloud_account();
        account.account_id = "account-a".into();
        store.cloud_mutate(|cloud| {
            cloud.replace(CloudSnapshot {
                account: Some(account),
                directory: vec![CloudDirectoryHostEntry {
                    host_id: "host-cloud".into(),
                    display_state: Default::default(),
                    displayed_online: false,
                    can_remove: false,
                    ..CloudDirectoryHostEntry::default()
                }],
                ..CloudSnapshot::default()
            });
        });
        let key = store.cloud_account_key();
        let generation = store.cloud_account_generation();
        assert!(key.is_some());

        store.reset_identity();

        assert_eq!(store.cloud_account_key(), key, "the account is not rebuilt");
        assert_eq!(
            store.cloud_account_generation(),
            generation,
            "a device reset is not an account identity change"
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.cloud.directory.len(), 1);
        assert!(snapshot.hosts.is_empty() && snapshot.default_host.is_none());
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
    fn active_host_selection_follows_core_order() {
        // 1. A still-valid current active Host wins over every fallback.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true), host("b", true)],
            ..ShellStatus::default()
        });
        store.set_active_host(Some("b".into()));
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true), host("b", true)],
            default_host: Some("a".into()),
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().active_host.as_deref(), Some("b"));

        // 2. The retained last session's Host seeds the active Host before the
        //    configured default.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true), host("b", true)],
            default_host: Some("a".into()),
            last_session: Some(LastSessionRef {
                host_id: "b".into(),
                session_id: "session".into(),
                title: "Session".into(),
            }),
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().active_host.as_deref(), Some("b"));

        // 3. The default Host seeds it when the last session belongs to a Host
        //    that is not in the list.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true), host("b", true)],
            default_host: Some("a".into()),
            last_session: Some(LastSessionRef {
                host_id: "gone".into(),
                session_id: "session".into(),
                title: "Session".into(),
            }),
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().active_host.as_deref(), Some("a"));

        // 4. The first online Host seeds it when there is no last session and no
        //    default.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("offline", false), host("online", true)],
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().active_host.as_deref(), Some("online"));

        // 5. The first Host is the final fallback when none is online.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("first", false), host("second", false)],
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().active_host.as_deref(), Some("first"));
    }

    #[test]
    fn landing_projection_covers_every_business_state() {
        // No local projection yet: a first load with no Hosts and no retained
        // session is restoring.
        let mut store = ShellStore::default();
        store.begin_load();
        assert_eq!(store.snapshot().landing, ShellLandingState::Restoring);

        // Unpaired: signed out with no Hosts.
        let mut store = ShellStore::default();
        store.apply(ShellStatus::default());
        assert_eq!(store.snapshot().landing, ShellLandingState::Unpaired);

        // Signed in without a paired Host.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: false,
            signed_in: true,
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().landing, ShellLandingState::SignedIn);

        // Paired: Core answers the active Host and the Policy A session.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true)],
            last_session: Some(LastSessionRef {
                host_id: "a".into(),
                session_id: "session-a".into(),
                title: "Session A".into(),
            }),
            ..ShellStatus::default()
        });
        store.set_landing_session(Some(SessionRef::new("a", "session-a")));
        assert_eq!(
            store.snapshot().landing,
            ShellLandingState::Paired {
                active_host_id: "a".into(),
                landing_session: Some(SessionRef::new("a", "session-a")),
            }
        );

        // Paired without a usable Host is the unpaired root.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: Vec::new(),
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().landing, ShellLandingState::Unpaired);

        // A terminal access failure wins over the paired projection.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true)],
            ..ShellStatus::default()
        });
        store.set_access(AccessState::Revoked);
        assert_eq!(store.snapshot().landing, ShellLandingState::Revoked);

        let error = AppError::from_code("protocol_version_incompatible");
        store.set_access(AccessState::UpgradeRequired(error.clone()));
        assert_eq!(
            store.snapshot().landing,
            ShellLandingState::UpgradeRequired { error }
        );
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
    fn a_host_rows_typed_connection_state_replaces_the_absent_string() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host("a", true)],
            ..ShellStatus::default()
        });
        let never_opened = store.snapshot();
        assert!(never_opened.hosts[0].connection_state.is_none());
        assert_eq!(
            never_opened.hosts[0].connection,
            HostConnectionState::NeverOpened
        );

        for (runtime, expected) in [
            (ConnectionState::Connecting, HostConnectionState::Connecting),
            (ConnectionState::Connected, HostConnectionState::Connected),
            (
                ConnectionState::Reconnecting,
                HostConnectionState::Reconnecting,
            ),
            (ConnectionState::Offline, HostConnectionState::Offline),
            (ConnectionState::Revoked, HostConnectionState::Revoked),
            (
                ConnectionState::Disconnected,
                HostConnectionState::Disconnected,
            ),
        ] {
            store.apply_connection(ConnectionSnapshot {
                host_id: "a".into(),
                state: runtime,
                code: None,
                since_unix_ms: 1,
            });
            assert_eq!(store.snapshot().hosts[0].connection, expected);
        }
    }

    #[test]
    fn the_shell_snapshot_projects_typed_service_account_and_device_access() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            service: "standalone".into(),
            account_state: "not_applicable".into(),
            device_access: "unpaired".into(),
            ..ShellStatus::default()
        });
        let standalone = store.snapshot();
        assert_eq!(standalone.service, "standalone");
        assert_eq!(standalone.service_kind, InstanceServiceKind::Standalone);
        assert_eq!(
            standalone.account_phase,
            InstanceAccountState::NotApplicable
        );
        assert_eq!(
            standalone.device_access_state,
            InstanceDeviceAccess::Unpaired
        );

        store.apply(ShellStatus {
            paired: true,
            signed_in: true,
            service: "whalerein_cloud".into(),
            account_state: "signed_in".into(),
            device_access: "ready".into(),
            ..ShellStatus::default()
        });
        let cloud = store.snapshot();
        assert_eq!(cloud.service, "whalerein_cloud");
        assert_eq!(cloud.service_kind, InstanceServiceKind::Cloud);
        assert_eq!(cloud.account_phase, InstanceAccountState::SignedIn);
        assert_eq!(cloud.device_access_state, InstanceDeviceAccess::Ready);
    }

    #[test]
    fn an_unrecognized_shell_wire_value_projects_the_typed_unknown() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            service: "future_service".into(),
            account_state: "future_phase".into(),
            device_access: "future_access".into(),
            ..ShellStatus::default()
        });
        let snapshot = store.snapshot();
        assert_eq!(snapshot.service, "future_service");
        assert_eq!(snapshot.service_kind, InstanceServiceKind::Unknown);
        assert_eq!(snapshot.account_phase, InstanceAccountState::Unknown);
        assert_eq!(snapshot.device_access_state, InstanceDeviceAccess::Unknown);
    }

    #[test]
    fn retained_operations_project_their_typed_kind() {
        let mut store = ShellStore::default();
        store.apply_retained_operations(RetainedOperations {
            retained: vec![operation("send-a", "send")],
            pending: vec![
                operation("control-a", "control"),
                operation("pair-a", "pairing"),
                operation("future-a", "future_kind"),
            ],
        });
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.retained_operations[0].operation_kind,
            RetainedOperationKind::Send
        );
        let kinds: Vec<RetainedOperationKind> = snapshot
            .pending_operations
            .iter()
            .map(|operation| operation.operation_kind)
            .collect();
        assert!(kinds.contains(&RetainedOperationKind::Control));
        assert!(kinds.contains(&RetainedOperationKind::Pairing));
        assert!(kinds.contains(&RetainedOperationKind::Unknown));
        // The legacy string field is unchanged.
        assert_eq!(snapshot.retained_operations[0].kind, "send");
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
    fn identity_reset_clears_device_state_and_keeps_account_state() {
        let mut store = ShellStore::default();
        store.apply_retained_operations(RetainedOperations {
            retained: vec![operation("send-a", "send")],
            pending: vec![operation("pair", "pairing")],
        });
        store.set_last_revocation(Some("revoked".into()));
        store.identity.remote_signout_pending = true;
        store.identity.device_access = "granted".into();
        store.identity.account_state = "signed_in".into();

        store.reset_identity();

        let snapshot = store.snapshot();
        assert!(snapshot.retained_operations.is_empty());
        assert!(snapshot.pending_operations.is_empty());
        assert!(snapshot.last_revocation_state.is_none());
        assert!(snapshot.device_access.is_empty());
        // A pending remote sign-out and the account state belong to the Cloud
        // account, which a device forget or revoke does not touch.
        assert!(snapshot.remote_signout_pending);
        assert_eq!(snapshot.account_state, "signed_in");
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
                    access: crate::app_state::snapshot::CloudHostAccess::Authorized {
                        online: true,
                    },

                    display_state: Default::default(),
                    displayed_online: false,
                    can_remove: false,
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

    #[test]
    fn empty_host_display_name_preserves_known_name_or_falls_back_to_host_id() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![
                HostInfo {
                    host_id: "h1".into(),
                    display_name: "Studio Mac".into(),
                    online: true,
                    ..HostInfo::default()
                },
                HostInfo {
                    host_id: "h2".into(),
                    display_name: String::new(),
                    online: false,
                    ..HostInfo::default()
                },
            ],
            ..ShellStatus::default()
        });
        let first = store.snapshot();
        assert_eq!(first.hosts[0].display_name, "Studio Mac");
        assert_eq!(first.hosts[1].display_name, "h2");

        // Reconnect status with an empty display_name must preserve "Studio Mac".
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![HostInfo {
                host_id: "h1".into(),
                display_name: String::new(),
                online: false,
                ..HostInfo::default()
            }],
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().hosts[0].display_name, "Studio Mac");
    }

    #[test]
    fn cloud_directory_backfills_missing_host_display_name() {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            signed_in: true,
            service: "whalerein_cloud".into(),
            hosts: vec![HostInfo {
                host_id: "ab5bd018fe7959e26".into(),
                display_name: String::new(),
                online: true,
                ..HostInfo::default()
            }],
            cloud: crate::app_state::snapshot::CloudSnapshot {
                account: Some(crate::app_state::snapshot::CloudAccountProfile {
                    account_id: "acct-1".into(),
                    issuer: "https://app.example.com".into(),
                    subject: "sub-1".into(),
                    email: "dev@example.com".into(),
                    workspace_id: "ws-1".into(),
                }),
                ..crate::app_state::snapshot::CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        assert_eq!(store.snapshot().hosts[0].display_name, "ab5bd018fe7959e26");

        // When `cloud_directory` resolves after `refresh_shell`, it must
        // backfill the human display name without waiting for another shell read.
        store.cloud_mutate(|cloud| {
            cloud.directory(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
                host_id: "ab5bd018fe7959e26".into(),
                display_name: "Studio Mac".into(),
                agent_count: 1,
                connected_clients: 1,
                summary_observed_at_unix_ms: 0,
                summary_stale: false,
                enrolled: true,
                online: true,
                presence: "online".into(),
                observation: "observed".into(),
                enrollment_state: "enrolled".into(),
                pairing_eligible: false,
                device_access: "granted".into(),
                access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },

                display_state: Default::default(),
                displayed_online: false,
                can_remove: false,
            }]);
        });
        assert_eq!(store.snapshot().hosts[0].display_name, "Studio Mac");
        assert!(store.snapshot().hosts[0].in_cloud_directory);
    }

    #[test]
    fn cloud_rows_resolve_displayed_online_and_removal_from_the_host_connection() {
        use crate::app_state::snapshot::{CloudDirectoryHostEntry, CloudHostAccess, CloudSnapshot};

        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            signed_in: true,
            service: "whalerein_cloud".into(),
            hosts: vec![host("reachable", true), host("unreachable", true)],
            cloud: CloudSnapshot {
                account: Some(crate::app_state::scenario::scenario_cloud_account()),
                ..CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        store.apply_connection(ConnectionSnapshot {
            host_id: "reachable".into(),
            state: ConnectionState::Connected,
            code: None,
            since_unix_ms: 1,
        });
        store.apply_connection(ConnectionSnapshot {
            host_id: "unreachable".into(),
            state: ConnectionState::Offline,
            code: Some("host_offline".into()),
            since_unix_ms: 2,
        });
        store.cloud_mutate(|cloud| {
            cloud.directory(vec![
                CloudDirectoryHostEntry {
                    host_id: "reachable".into(),
                    enrolled: true,
                    online: true,
                    enrollment_state: "enrolled".into(),
                    device_access: "granted".into(),
                    ..CloudDirectoryHostEntry::default()
                },
                CloudDirectoryHostEntry {
                    host_id: "unreachable".into(),
                    enrolled: true,
                    online: true,
                    enrollment_state: "enrolled".into(),
                    device_access: "granted".into(),
                    ..CloudDirectoryHostEntry::default()
                },
                // No Host row yet: Cloud presence is the pre-probe fallback.
                CloudDirectoryHostEntry {
                    host_id: "unknown".into(),
                    enrolled: true,
                    online: true,
                    enrollment_state: "enrolled".into(),
                    device_access: "granted".into(),
                    ..CloudDirectoryHostEntry::default()
                },
                // A disabled enrollment is never actionable.
                CloudDirectoryHostEntry {
                    host_id: "disabled".into(),
                    enrolled: true,
                    online: true,
                    enrollment_state: "enrollment_disabled".into(),
                    device_access: "granted".into(),
                    ..CloudDirectoryHostEntry::default()
                },
            ]);
        });

        let rows = store.snapshot().cloud.directory;
        let row = |host_id: &str| {
            rows.iter()
                .find(|entry| entry.host_id == host_id)
                .expect("directory row")
        };
        // The Host connection is authoritative once this device has a snapshot.
        assert_eq!(
            row("reachable").access,
            CloudHostAccess::Authorized { online: true }
        );
        assert_eq!(
            row("reachable").display_state,
            CloudHostDisplayState::Online
        );
        assert!(row("reachable").displayed_online);
        assert!(!row("reachable").can_remove);
        assert_eq!(
            row("unreachable").access,
            CloudHostAccess::Authorized { online: true }
        );
        assert_eq!(
            row("unreachable").display_state,
            CloudHostDisplayState::ConnectionError {
                code: "host_offline".into()
            }
        );
        assert!(!row("unreachable").displayed_online);
        assert!(
            row("unreachable").can_remove,
            "a computer this device cannot reach stays removable"
        );
        // Cloud presence is only the fallback before the first probe.
        assert_eq!(row("unknown").display_state, CloudHostDisplayState::Online);
        assert!(row("unknown").displayed_online);
        assert!(!row("unknown").can_remove);
        assert_eq!(row("disabled").access, CloudHostAccess::Unavailable);
        assert_eq!(
            row("disabled").display_state,
            CloudHostDisplayState::Unavailable
        );
        assert!(!row("disabled").displayed_online);
        assert!(row("disabled").can_remove);
    }

    #[test]
    fn shell_apply_does_not_regress_live_connection_snapshot() {
        let mut store = ShellStore::default();
        let host = HostInfo {
            host_id: "h1".into(),
            display_name: "Studio Mac".into(),
            online: true,
            ..HostInfo::default()
        };
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host.clone()],
            ..ShellStatus::default()
        });
        store.apply_connection(ConnectionSnapshot {
            host_id: "h1".into(),
            state: crate::api::ConnectionState::Connected,
            code: None,
            since_unix_ms: 2_000,
        });
        assert_eq!(
            store.snapshot().hosts[0].connection_state.as_deref(),
            Some("connected")
        );

        // A concurrent shell load that sampled empty or older `Connecting`
        // must not regress the live `Connected` state.
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host.clone()],
            connections: vec![],
            ..ShellStatus::default()
        });
        assert_eq!(
            store.snapshot().hosts[0].connection_state.as_deref(),
            Some("connected")
        );

        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host.clone()],
            connections: vec![ConnectionSnapshot {
                host_id: "h1".into(),
                state: crate::api::ConnectionState::Connecting,
                code: None,
                since_unix_ms: 1_500,
            }],
            ..ShellStatus::default()
        });
        assert_eq!(
            store.snapshot().hosts[0].connection_state.as_deref(),
            Some("connected")
        );

        // A strictly newer snapshot IS accepted, and removing the Host drops it.
        store.apply(ShellStatus {
            paired: true,
            hosts: vec![host],
            connections: vec![ConnectionSnapshot {
                host_id: "h1".into(),
                state: crate::api::ConnectionState::Reconnecting,
                code: None,
                since_unix_ms: 3_000,
            }],
            ..ShellStatus::default()
        });
        assert_eq!(
            store.snapshot().hosts[0].connection_state.as_deref(),
            Some("reconnecting")
        );

        store.apply(ShellStatus {
            paired: true,
            hosts: vec![],
            ..ShellStatus::default()
        });
        assert!(store.snapshot().hosts.is_empty());
    }

    #[test]
    fn push_generation_fences_stale_responses_and_coalesced_regressions() {
        let mut store = ShellStore::default();
        let initial_pending = PushSnapshot {
            sync_pending: true,
            registration_ready: false,
            ..PushSnapshot::default()
        };
        // Generation 0 has not settled yet: an initial pending read (e.g. after
        // cold start or sign-in reconcile) must apply instead of being dropped.
        store.apply_push_for_generation(0, initial_pending.clone());
        assert!(store.snapshot().push.sync_pending);

        let gen1 = store.next_push_generation();
        let settled_gen1 = PushSnapshot {
            sync_pending: false,
            registration_ready: true,
            ..PushSnapshot::default()
        };
        let pending_gen1 = PushSnapshot {
            sync_pending: true,
            registration_ready: false,
            ..PushSnapshot::default()
        };

        // Settled gen1 applies cleanly.
        store.apply_push_for_generation(gen1, settled_gen1.clone());
        assert!(!store.snapshot().push.sync_pending);
        assert!(store.snapshot().push.registration_ready);

        // A late coalesced duplicate for the same generation must not regress
        // an already-settled projection back to sync_pending = true.
        store.apply_push_for_generation(gen1, pending_gen1.clone());
        assert!(!store.snapshot().push.sync_pending);
        assert!(store.snapshot().push.registration_ready);

        // A newer write advances the generation; a late response from gen1 is
        // dropped rather than overwriting gen2.
        let gen2 = store.next_push_generation();
        let cleared_gen2 = PushSnapshot::default();
        store.apply_push_for_generation(gen2, cleared_gen2.clone());
        store.apply_push_for_generation(gen1, settled_gen1.clone());
        assert_eq!(store.snapshot().push, cleared_gen2);

        // A failure at the current generation still surfaces its error code.
        let failed_gen2 = PushSnapshot {
            sync_pending: true,
            last_error_code: Some("timeout".into()),
            ..PushSnapshot::default()
        };
        store.apply_push_for_generation(gen2, failed_gen2.clone());
        assert_eq!(store.snapshot().push, failed_gen2);

        // Resetting on sign-out advances the generation so in-flight gen2
        // completions cannot resurrect push state after sign-out.
        store.reset_push();
        assert_eq!(store.snapshot().push, PushSnapshot::default());
        store.apply_push_for_generation(gen2, settled_gen1);
        assert_eq!(store.snapshot().push, PushSnapshot::default());
    }

    #[test]
    fn identity_reset_fences_in_flight_push_generation() {
        let mut store = ShellStore::default();
        let old_generation = store.current_push_generation();
        let old_pending = PushSnapshot {
            sync_pending: true,
            registration_ready: false,
            ..PushSnapshot::default()
        };
        let old_settled = PushSnapshot {
            sync_pending: false,
            registration_ready: true,
            ..PushSnapshot::default()
        };
        store.apply_push_for_generation(old_generation, old_pending);
        assert!(store.snapshot().push.sync_pending);

        store.reset_identity();
        assert_eq!(store.snapshot().push, PushSnapshot::default());
        assert!(
            store.current_push_generation() > old_generation,
            "an identity reset must advance the push fence"
        );

        // The old identity's in-flight response arrives after Forget/Revoke.
        store.apply_push_for_generation(old_generation, old_settled);
        assert_eq!(
            store.snapshot().push,
            PushSnapshot::default(),
            "a pre-reset push response must not resurrect registration state"
        );

        // The replacement identity's retry at its own current generation is
        // still admitted.
        let new_generation = store.current_push_generation();
        let new_pending = PushSnapshot {
            sync_pending: true,
            registration_ready: false,
            last_error_code: None,
            ..PushSnapshot::default()
        };
        store.apply_push_for_generation(new_generation, new_pending.clone());
        assert_eq!(store.snapshot().push, new_pending);
    }
}

#[cfg(test)]
mod bug040_landing_projection_tests {
    use super::*;
    use crate::api::ConnectionState;
    use crate::app_state::scenario::scenario_cloud_account;
    use crate::app_state::snapshot::{
        CloudDirectoryHostEntry, CloudHostAccess, CloudHostDisplayState, CloudLandingAction,
        CloudSnapshot,
    };

    fn host(id: &str, online: bool) -> HostInfo {
        HostInfo {
            host_id: id.into(),
            display_name: format!("Host {id}"),
            online,
            ..HostInfo::default()
        }
    }

    fn landing_with(
        cloud_online: bool,
        device_access: &str,
        connection: Option<(ConnectionState, Option<&str>)>,
    ) -> (CloudLandingAction, CloudHostDisplayState, bool, bool) {
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            signed_in: true,
            service: "whalerein_cloud".into(),
            hosts: vec![host("h1", true)],
            cloud: CloudSnapshot {
                account: Some(scenario_cloud_account()),
                ..CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        if let Some((state, code)) = connection {
            store.apply_connection(ConnectionSnapshot {
                host_id: "h1".into(),
                state,
                code: code.map(str::to_owned),
                since_unix_ms: 1,
            });
        }
        store.cloud_mutate(|cloud| {
            cloud.directory(vec![CloudDirectoryHostEntry {
                host_id: "h1".into(),
                enrolled: true,
                online: cloud_online,
                enrollment_state: "enrolled".into(),
                device_access: device_access.into(),
                pairing_eligible: device_access == "absent",
                ..CloudDirectoryHostEntry::default()
            }]);
        });
        let cloud = store.snapshot().cloud;
        let row = &cloud.directory[0];
        (
            cloud.landing,
            row.display_state.clone(),
            row.displayed_online,
            row.can_remove,
        )
    }

    #[test]
    fn landing_uses_projected_cloud_presence_after_host_overlay() {
        use ConnectionState::{Connected, Connecting, Offline, Reconnecting};
        // Raw Cloud online + local offline/error: the row is not displayed
        // online and is removable, so the landing must not auto-open it.
        let (landing, state, displayed, can_remove) =
            landing_with(true, "granted", Some((Offline, Some("host_offline"))));
        assert_eq!(
            state,
            CloudHostDisplayState::ConnectionError {
                code: "host_offline".into()
            }
        );
        assert!(!displayed);
        assert!(can_remove);
        assert_eq!(
            landing,
            CloudLandingAction::ShowPicker,
            "a locally unreachable sole authorized host must not be opened by landing"
        );

        // Raw Cloud offline/stale + local Connected: the projected row is
        // online, so the sole authorized Host is the landing target.
        let (landing, state, displayed, can_remove) =
            landing_with(false, "granted", Some((Connected, None)));
        assert_eq!(state, CloudHostDisplayState::Online);
        assert!(displayed);
        assert!(!can_remove);
        assert_eq!(
            landing,
            CloudLandingAction::OpenAuthorized {
                host_id: "h1".into()
            },
            "a locally connected sole authorized host opens even when raw Cloud presence is stale"
        );

        // Eligible row with raw online but a local terminal connection error
        // must not auto-connect (the shell's connect guard follows projection).
        let (landing, state, displayed, can_remove) =
            landing_with(true, "absent", Some((Offline, Some("revoked"))));
        assert_eq!(
            state,
            CloudHostDisplayState::ConnectionError {
                code: "revoked".into()
            }
        );
        assert!(!displayed);
        assert!(can_remove);
        assert_eq!(landing, CloudLandingAction::ShowPicker);

        // Connecting/Reconnecting are not displayed online: the connection
        // overlay wins over raw Cloud presence and landing asks rather than
        // auto-routing while the Host is mid-connect.
        for transient in [Connecting, Reconnecting] {
            let (landing, state, displayed, can_remove) =
                landing_with(true, "granted", Some((transient, None)));
            assert!(
                matches!(
                    state,
                    CloudHostDisplayState::Connecting | CloudHostDisplayState::Reconnecting
                ),
                "transient state projects to its own display state: {state:?}"
            );
            assert!(!displayed);
            assert!(can_remove);
            assert_eq!(
                landing,
                CloudLandingAction::ShowPicker,
                "mid-connect/reconnect is not projected online, so landing must not auto-open"
            );
        }

        // No connection snapshot yet: raw Cloud presence remains the fallback.
        let (landing, state, displayed, can_remove) = landing_with(true, "granted", None);
        assert_eq!(state, CloudHostDisplayState::Online);
        assert!(displayed);
        assert!(!can_remove);
        assert_eq!(
            landing,
            CloudLandingAction::OpenAuthorized {
                host_id: "h1".into()
            }
        );

        // Multiple projected-online rows: picker. Raw-online row projected
        // offline does not count toward the online set.
        let mut store = ShellStore::default();
        store.apply(ShellStatus {
            paired: true,
            signed_in: true,
            service: "whalerein_cloud".into(),
            hosts: vec![host("h1", true), host("h2", true)],
            cloud: CloudSnapshot {
                account: Some(scenario_cloud_account()),
                ..CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        for host_id in ["h1", "h2"] {
            store.apply_connection(ConnectionSnapshot {
                host_id: host_id.into(),
                state: Connected,
                code: None,
                since_unix_ms: 1,
            });
        }
        store.cloud_mutate(|cloud| {
            cloud.directory(vec![
                CloudDirectoryHostEntry {
                    host_id: "h1".into(),
                    enrolled: true,
                    online: true,
                    enrollment_state: "enrolled".into(),
                    device_access: "granted".into(),
                    ..CloudDirectoryHostEntry::default()
                },
                CloudDirectoryHostEntry {
                    host_id: "h2".into(),
                    enrolled: true,
                    online: true,
                    enrollment_state: "enrolled".into(),
                    device_access: "granted".into(),
                    ..CloudDirectoryHostEntry::default()
                },
            ]);
        });
        assert_eq!(
            store.snapshot().cloud.landing,
            CloudLandingAction::ShowPicker
        );
        // h2 goes locally offline: h1 is the sole projected-online host.
        store.apply_connection(ConnectionSnapshot {
            host_id: "h2".into(),
            state: Offline,
            code: Some("host_offline".into()),
            since_unix_ms: 2,
        });
        assert_eq!(
            store.snapshot().cloud.landing,
            CloudLandingAction::OpenAuthorized {
                host_id: "h1".into()
            }
        );

        // Signed out/no directory: no landing target.
        let signed_out = ShellStore::default();
        assert_eq!(
            signed_out.snapshot().cloud.landing,
            CloudLandingAction::ShowPicker
        );
        // Raw classify stays the pre-overlay rule used by CloudStore itself.
        let raw = [CloudDirectoryHostEntry {
            host_id: "h1".into(),
            enrolled: true,
            online: true,
            enrollment_state: "enrolled".into(),
            device_access: "granted".into(),
            access: CloudHostAccess::Authorized { online: true },
            ..CloudDirectoryHostEntry::default()
        }];
        assert_eq!(
            CloudLandingAction::classify(&raw),
            CloudLandingAction::OpenAuthorized {
                host_id: "h1".into()
            },
            "raw classify is unchanged for pre-overlay CloudStore snapshot"
        );
    }
}
