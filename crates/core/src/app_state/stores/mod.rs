//! The six cross-platform stores.
//!
//! Each store owns one revision counter and one immutable snapshot. Stores never
//! perform I/O; the controller translates user intents, calls the backend and
//! then applies a pure transition here.

pub(crate) mod attachments;
pub(crate) mod cloud;
pub(crate) mod conversation;
pub(crate) mod diagnostics;
#[cfg(test)]
mod invariants_proptest;
pub(crate) mod op_fence;
pub(crate) mod pairing;
pub(crate) mod session_list;
pub(crate) mod session_management;
pub(crate) mod shell;

use crate::app_state::scope::{AccountEpoch, AccountScope, IdentityEpoch, ScopeToken};
use crate::app_state::snapshot::{
    AllStoresSnapshot, AttachmentsSnapshot, ConversationSnapshot, DiagnosticsSnapshot,
    SessionListSnapshot, SessionManagementSnapshot, ShellSnapshot, StoreScope, StoreSnapshot,
};

/// Page size Core asks the Host for; the Host clamps to its own limits.
pub(crate) const SESSION_PAGE_LIMIT: u32 = 50;

/// Every store in one value.
#[derive(Default)]
pub(crate) struct AppState {
    pub shell: shell::ShellStore,
    pub session_list: session_list::SessionListStore,
    pub conversation: conversation::ConversationStore,
    pub session_management: session_management::SessionManagementStore,
    pub attachments: attachments::AttachmentStore,
    pub diagnostics: diagnostics::DiagnosticsStore,
    /// Monotonic identity fence, advanced by [`AppState::reset_identity`].
    identity_epoch: IdentityEpoch,
}

impl AppState {
    /// Capture a result token for the current identity and Cloud account.
    pub(crate) fn scope(&self, account: AccountScope) -> ScopeToken {
        ScopeToken::account(
            self.identity_epoch,
            AccountEpoch::new(
                self.shell.cloud_account_key(),
                self.shell.cloud_account_generation(),
                account,
            ),
        )
    }

    /// Capture a result token for the current Cloud account only. Use it for
    /// operations that belong to the account rather than to the paired device.
    pub(crate) fn account_scope(&self, account: AccountScope) -> ScopeToken {
        ScopeToken::account_only(AccountEpoch::new(
            self.shell.cloud_account_key(),
            self.shell.cloud_account_generation(),
            account,
        ))
    }

    /// Capture a result token that is scoped to the current identity only.
    pub(crate) fn identity_scope(&self) -> ScopeToken {
        ScopeToken::identity(self.identity_epoch)
    }

    /// True when a result captured with `token` still belongs to this state.
    pub(crate) fn scope_accepts(&self, token: &ScopeToken) -> bool {
        token.accepts(
            self.identity_epoch,
            self.shell.cloud_account_key().as_ref(),
            self.shell.cloud_review_account_key().as_ref(),
            self.shell.cloud_account_generation(),
        )
    }

    /// Close the open conversation and release the management scope bound to
    /// it. A Host-only management scope is preserved so a subsequent Host
    /// catalog read can still bind its Host.
    pub(crate) fn close_conversation(&mut self) {
        self.conversation.close();
        self.session_management.release_session_scope();
    }

    /// Advance the identity epoch and drop every identity-scoped projection in
    /// one transition.
    ///
    /// The exhaustive destructuring makes classifying a newly added store a
    /// compile error instead of a silently missed reset hook.
    pub(crate) fn reset_identity(&mut self) {
        self.close_conversation();
        self.identity_epoch = self.identity_epoch.advance();
        let AppState {
            shell,
            session_list,
            conversation: _,
            session_management,
            attachments,
            diagnostics,
            identity_epoch: _,
        } = self;
        shell.reset_identity();
        session_list.reset_identity();
        session_management.reset_identity();
        attachments.reset_identity();
        // Diagnostics holds one redacted capture chosen by the user, not a
        // signed-in projection, so an identity reset leaves it intact.
        let _ = diagnostics;
    }

    /// Mutate the Cloud store and remove Cloud-derived Host rows when the
    /// Cloud account epoch advances. Sibling-store reconciliation is done once
    /// by `Shared::mutate`, including when a same-id Host survives the switch.
    pub(crate) fn mutate_cloud<T>(
        &mut self,
        change: impl FnOnce(&mut cloud::CloudStore) -> T,
    ) -> T {
        let before = self.shell.cloud_account_generation();
        let out = self.shell.cloud_mutate(change);
        if self.shell.cloud_account_generation() != before {
            let _ = self.shell.clear_account_derived_hosts();
        }
        out
    }

    /// Apply a fenced shell status. Sibling-store Host reconciliation is done
    /// once by `Shared::mutate` after the shell state mutation.
    ///
    /// `recovery_floor` is the access-failure sequence the caller observed before
    /// this load began (or before its Bootstrap generation began). A load may only
    /// *recover* a retained access failure when no failure has been recorded since
    /// that observation: a shell read that started before a concurrent background
    /// branch proved the grant revoked must not erase that proof.
    pub(crate) fn apply_shell_load(
        &mut self,
        token: op_fence::OpToken,
        recovery_floor: u64,
        status: crate::app_state::backend::ShellStatus,
    ) {
        // A load only proves recovery when the device grant itself is healthy.
        // A paired/signed-in shell can still report a revoked, revoking,
        // sign-in-required or unavailable grant, and clearing the access state
        // in that case would resurrect the UI on a device that Core knows is
        // revoked.
        //
        // Recovery also requires that no access failure has been recorded since
        // the caller observed its recovery floor. A load that was in flight when a
        // background branch committed `Revoked` must not clear it: both branches
        // publish through this store, and last-commit-wins would make revocation
        // detection depend on which network call happened to finish first.
        let recovers_access = (status.signed_in || status.paired)
            && matches!(
                status.device_access.as_str(),
                "ready" | "granted" | "unpaired"
            )
            && self.shell.access_recovery_allowed(recovery_floor);
        let applied = self.shell.apply_load(token, status);
        if applied && recovers_access {
            self.shell.clear_access();
        }
    }

    /// Apply the cache-derived shell projection published before any network
    /// read on a cold start.
    ///
    /// Deliberately distinct from [`AppState::apply_shell_load`]: the cache
    /// cannot prove recovery, so this transition must not run its
    /// `recovers_access` rule and must not touch `access`, `loading`, `error` or
    /// `device_access`. Only the authoritative load that follows may change
    /// them.
    pub(crate) fn apply_cache_first(&mut self, status: crate::app_state::backend::ShellStatus) {
        self.shell.apply_cache_first(status);
    }

    /// Reconcile the shell's Policy A landing session from the active Host's
    /// current session list.
    ///
    /// This is the one place the cold-launch landing session is decided: the
    /// retained last session is projected only while it belongs to Core's active
    /// Host, its row is present in the active Host's session list and the row
    /// status still says the turn is running or waiting for the user. It runs on
    /// every state transition (see `Shared::mutate`) so the projection never
    /// depends on the shell re-deriving policy from session rows.
    pub(crate) fn reconcile_landing(&mut self) {
        let session = self.shell.landing_candidate().filter(|session| {
            self.session_list.host_id() == session.host_id
                && self
                    .session_list
                    .row(&session.host_id, &session.session_id)
                    .is_some_and(|row| {
                        matches!(
                            row.status,
                            crate::app_state::snapshot::SessionStatus::Running
                                | crate::app_state::snapshot::SessionStatus::NeedsConfirmation
                        )
                    })
        });
        self.shell.set_landing_session(session);
    }

    /// Reconcile the session-list connection badge from the selected Host's
    /// current monitor state.
    ///
    /// The badge is the one session-list display field that depends on the
    /// shell store, so it is refreshed once per transition after every store
    /// applied its change. The projection is a pure join; only a changed badge
    /// bumps the session-list revision.
    pub(crate) fn reconcile_session_list_connection(&mut self) {
        let host_id = self.session_list.host_id().to_owned();
        let host = self.shell.host_row(&host_id);
        self.session_list.reconcile_host_connection(host.as_ref());
    }

    /// Drop projections belonging to `removed_hosts` from every store.
    ///
    /// Uses exhaustive destructuring so adding a new store is a compile error
    /// until its account-switch rule is decided.
    pub(crate) fn clear_hosts_from_stores(&mut self, removed_hosts: &[String]) {
        if removed_hosts.is_empty() {
            return;
        }
        if self
            .conversation
            .session()
            .is_some_and(|session| removed_hosts.contains(&session.host_id))
        {
            self.close_conversation();
        }
        let AppState {
            shell: _,
            session_list,
            conversation: _,
            session_management,
            attachments,
            diagnostics,
            identity_epoch: _,
        } = self;
        session_list.clear_hosts(removed_hosts);
        session_management.clear_hosts(removed_hosts);
        attachments.clear_hosts(removed_hosts);
        // Diagnostics holds one redacted capture chosen by the user, not a
        // Host-scoped projection.
        let _ = diagnostics;
    }

    pub(crate) fn shell_snapshot(&self) -> ShellSnapshot {
        self.shell.snapshot()
    }

    pub(crate) fn session_list_snapshot(&self) -> SessionListSnapshot {
        self.session_list.snapshot()
    }

    pub(crate) fn conversation_snapshot(&self) -> ConversationSnapshot {
        self.conversation.snapshot()
    }

    pub(crate) fn session_management_snapshot(&self) -> SessionManagementSnapshot {
        self.session_management.snapshot()
    }

    pub(crate) fn attachments_snapshot(&self) -> AttachmentsSnapshot {
        self.attachments.snapshot()
    }

    pub(crate) fn diagnostics_snapshot(&self) -> DiagnosticsSnapshot {
        self.diagnostics.snapshot()
    }

    pub(crate) fn all(&self) -> AllStoresSnapshot {
        AllStoresSnapshot {
            shell: self.shell_snapshot(),
            session_list: self.session_list_snapshot(),
            conversation: self.conversation_snapshot(),
            session_management: self.session_management_snapshot(),
            attachments: self.attachments_snapshot(),
            diagnostics: self.diagnostics_snapshot(),
        }
    }

    /// Snapshot for one scope.
    pub(crate) fn snapshot(&self, scope: StoreScope) -> StoreSnapshot {
        match scope {
            StoreScope::Shell => StoreSnapshot::Shell(self.shell_snapshot()),
            StoreScope::SessionList => StoreSnapshot::SessionList(self.session_list_snapshot()),
            StoreScope::Conversation => StoreSnapshot::Conversation(self.conversation_snapshot()),
            StoreScope::SessionManagement => {
                StoreSnapshot::SessionManagement(self.session_management_snapshot())
            }
            StoreScope::Attachments => StoreSnapshot::Attachments(self.attachments_snapshot()),
            StoreScope::Diagnostics => StoreSnapshot::Diagnostics(self.diagnostics_snapshot()),
            StoreScope::All => StoreSnapshot::All(self.all()),
        }
    }
}

/// Revision a scope currently reports, used to decide whether to publish.
pub(crate) fn revision_of(state: &AppState, scope: StoreScope) -> u64 {
    match scope {
        StoreScope::Shell => state.shell.revision(),
        StoreScope::SessionList => state.session_list.revision(),
        StoreScope::Conversation => state.conversation.revision(),
        StoreScope::SessionManagement => state.session_management.revision(),
        StoreScope::Attachments => state.attachments.revision(),
        StoreScope::Diagnostics => state.diagnostics.revision(),
        StoreScope::All => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{HostInfo, SessionList, SessionSummary};
    use crate::app_state::backend::ShellStatus;
    use crate::app_state::snapshot::SessionRef;

    fn summary(id: &str) -> SessionSummary {
        SessionSummary {
            session_id: id.to_owned(),
            title: format!("session {id}"),
            cwd: "/work".to_owned(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: "local".to_owned(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id: "agent".to_owned(),
            needs_confirmation: false,
        }
    }

    #[test]
    fn identity_reset_registers_every_identity_scoped_store() {
        let mut state = AppState::default();
        let before = state.identity_scope();
        // Explicit registry: adding a store without classifying its identity
        // scope is a compile error here as well as in `reset_identity`.
        let AppState {
            shell: _,
            session_list: _,
            conversation: _,
            session_management: _,
            attachments: _,
            diagnostics: _,
            identity_epoch: _,
        } = &state;

        state.shell.apply(ShellStatus {
            paired: true,
            hosts: vec![HostInfo {
                host_id: "host".to_owned(),
                display_name: "Host".to_owned(),
                online: true,
                ..HostInfo::default()
            }],
            ..ShellStatus::default()
        });
        let load = state.session_list.begin_load("host");
        state.session_list.apply_page(
            load,
            "host",
            &SessionList {
                sessions: vec![summary("session")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        let session = SessionRef::new("host", "session");
        state.conversation.open(&session);
        state.session_management.set_scope("host", Some("session"));
        state.session_management.begin_catalog();
        state
            .attachments
            .begin_download(&session, "attachment", "file.txt", "text/plain");
        state.diagnostics.apply(&crate::api::DiagnosticsSnapshot {
            schema: "whalerein/diagnostics/v1".to_owned(),
            capture_id: "capture".to_owned(),
            capture_time_unix_ms: 1,
            bytes: Vec::new(),
            text: String::new(),
            summary: String::new(),
            redaction_fields: Vec::new(),
            last_failure_code: None,
            last_failure_layer: None,
            last_failure_stage: None,
            core_version: "0.1.0".to_owned(),
            protocol_version: None,
            address: None,
            fields: Vec::new(),
            hosts: Vec::new(),
        });

        assert!(!state.shell.snapshot().hosts.is_empty());
        assert!(!state.session_list.snapshot().rows.is_empty());
        assert!(state.conversation.snapshot().session.is_some());
        assert_eq!(state.session_management.snapshot().host_id, "host");
        assert!(!state.attachments.snapshot().transfers.is_empty());
        assert!(state.scope_accepts(&before));

        state.reset_identity();

        // Every identity-scoped store registered above must be empty, and the
        // epoch must reject work captured before the reset.
        assert!(!state.scope_accepts(&before));
        assert!(state.scope_accepts(&state.identity_scope()));
        assert!(state.shell.snapshot().hosts.is_empty());
        assert!(state.session_list.snapshot().rows.is_empty());
        assert!(state.conversation.snapshot().session.is_none());
        assert!(state.session_management.snapshot().host_id.is_empty());
        assert!(state.attachments.snapshot().transfers.is_empty());
        // Diagnostics is intentionally identity-independent redacted evidence.
        assert_eq!(
            state.diagnostics.snapshot().capture_id.as_deref(),
            Some("capture")
        );
    }

    #[test]
    fn cache_first_projection_never_clears_an_authoritative_access_state() {
        use crate::app_state::snapshot::AccessState;

        let mut state = AppState::default();
        // A previous authoritative load proved a revoked device grant, and a
        // shell load is still in flight.
        state.shell.apply(ShellStatus {
            paired: true,
            signed_in: true,
            device_access: "revoked".to_owned(),
            ..ShellStatus::default()
        });
        state.shell.set_access(AccessState::Revoked);
        state.shell.begin_load();

        // The cache-first projection reports a healthy-looking, paired and
        // signed-in profile with fresh Hosts.
        state.apply_cache_first(ShellStatus {
            paired: true,
            signed_in: true,
            device_access: "ready".to_owned(),
            hosts: vec![HostInfo {
                host_id: "host-cached".to_owned(),
                display_name: "Cached Host".to_owned(),
                online: true,
                ..HostInfo::default()
            }],
            ..ShellStatus::default()
        });

        let snapshot = state.shell_snapshot();
        // The cache published the rows it owns.
        assert_eq!(snapshot.hosts.len(), 1);
        assert_eq!(snapshot.hosts[0].host_id, "host-cached");
        // …and left every authoritative field exactly as the control plane
        // proved it.
        assert_eq!(snapshot.access, AccessState::Revoked);
        assert!(
            snapshot.loading,
            "an in-flight authoritative load keeps the indicator"
        );
        assert!(snapshot.error.is_none());
        assert_eq!(snapshot.device_access, "revoked");
    }

    #[test]
    fn session_list_badge_joins_the_shell_host_connection() {
        use crate::app_state::snapshot::{
            SessionConnectionPresentation, SessionListAgentSummary, SessionStatus,
        };

        let mut state = AppState::default();
        state.shell.apply(ShellStatus {
            paired: true,
            hosts: vec![HostInfo {
                host_id: "host".to_owned(),
                display_name: "Host".to_owned(),
                online: true,
                ..HostInfo::default()
            }],
            ..ShellStatus::default()
        });
        let token = state.session_list.begin_load("host");
        state.session_list.apply_page(
            token,
            "host",
            &SessionList {
                sessions: vec![summary("session")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[SessionListAgentSummary {
                agent_id: "agent".to_owned(),
                name: "DSH".to_owned(),
                origin: Some("dsh".to_owned()),
                is_online: true,
                needs_confirmation_count: 0,
            }],
            false,
        );
        assert_eq!(state.session_list.snapshot().rows.len(), 1);
        assert_eq!(
            state.session_list.snapshot().rows[0].status,
            SessionStatus::Idle
        );

        // The badge starts as the opening sync until the Host monitor reports
        // a connected Host with a live inventory.
        state.reconcile_session_list_connection();
        let mut snapshot = state.session_list.snapshot();
        assert_eq!(
            snapshot.connection_presentation,
            SessionConnectionPresentation::Healthy {
                agent_count: Some(1)
            }
        );

        // A monitor transition republishes the list with the offline copy even
        // though the inventory itself did not change.
        let revision = snapshot.revision;
        state
            .shell
            .apply_connection(crate::api::ConnectionSnapshot {
                host_id: "host".to_owned(),
                state: crate::api::ConnectionState::Offline,
                code: None,
                since_unix_ms: 2,
            });
        state.reconcile_session_list_connection();
        snapshot = state.session_list.snapshot();
        assert_eq!(
            snapshot.connection_presentation,
            SessionConnectionPresentation::HostOffline { cached: false }
        );
        assert!(
            snapshot.revision > revision,
            "a changed badge must republish the session list"
        );
    }

    /// Apply one session page with a single row carrying `running` and
    /// `needs_confirmation`, used by the Policy A tests.
    fn seeded_state(
        session: &str,
        running: bool,
        needs_confirmation: bool,
    ) -> crate::app_state::stores::AppState {
        let mut state = AppState::default();
        state.shell.apply(ShellStatus {
            paired: true,
            hosts: vec![HostInfo {
                host_id: "host".to_owned(),
                display_name: "Host".to_owned(),
                online: true,
                ..HostInfo::default()
            }],
            last_session: Some(crate::app_state::snapshot::LastSessionRef {
                host_id: "host".to_owned(),
                session_id: session.to_owned(),
                title: "Session".to_owned(),
            }),
            ..ShellStatus::default()
        });
        let mut row = summary(session);
        row.running = running;
        row.needs_confirmation = needs_confirmation;
        let token = state.session_list.begin_load("host");
        state.session_list.apply_page(
            token,
            "host",
            &SessionList {
                sessions: vec![row],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        state.reconcile_landing();
        state
    }

    #[test]
    fn policy_a_projects_only_a_running_or_confirming_active_host_session() {
        // Running: the last session is the direct cold-launch landing.
        let state = seeded_state("session", true, false);
        assert_eq!(
            state.shell_snapshot().landing.landing_session(),
            Some(&SessionRef::new("host", "session"))
        );

        // Waiting for the user is the other direct-open status.
        let state = seeded_state("session", false, true);
        assert_eq!(
            state.shell_snapshot().landing.landing_session(),
            Some(&SessionRef::new("host", "session"))
        );

        // Idle: land on the workbench instead.
        let state = seeded_state("session", false, false);
        assert_eq!(state.shell_snapshot().landing.landing_session(), None);
    }

    #[test]
    fn policy_a_requires_the_row_and_the_active_host() {
        // The retained last session's row is absent from the loaded list.
        let mut state = AppState::default();
        state.shell.apply(ShellStatus {
            paired: true,
            hosts: vec![HostInfo {
                host_id: "host".to_owned(),
                display_name: "Host".to_owned(),
                online: true,
                ..HostInfo::default()
            }],
            last_session: Some(crate::app_state::snapshot::LastSessionRef {
                host_id: "host".to_owned(),
                session_id: "missing".to_owned(),
                title: "Missing".to_owned(),
            }),
            ..ShellStatus::default()
        });
        let token = state.session_list.begin_load("host");
        state.session_list.apply_page(
            token,
            "host",
            &SessionList {
                sessions: vec![summary("other")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        state.reconcile_landing();
        assert_eq!(state.shell_snapshot().landing.landing_session(), None);

        // The last session belongs to another Host than Core's active Host.
        let mut state = seeded_state("session", true, false);
        state
            .shell
            .set_last_session(Some(crate::app_state::snapshot::LastSessionRef {
                host_id: "other-host".to_owned(),
                session_id: "session".to_owned(),
                title: "Other".to_owned(),
            }));
        state.reconcile_landing();
        assert_eq!(state.shell_snapshot().landing.landing_session(), None);
    }

    fn cloud_account(id: &str) -> crate::app_state::snapshot::CloudAccountProfile {
        let mut account = crate::app_state::scenario::scenario_cloud_account();
        account.account_id = id.to_owned();
        account.workspace_id = format!("workspace-{id}");
        account
    }

    #[test]
    fn account_switch_clears_cloud_derived_hosts_and_projections_with_reset_notice() {
        use crate::app_state::snapshot::CloudSnapshot;

        let mut state = AppState::default();
        state.shell.apply(ShellStatus {
            paired: true,
            signed_in: true,
            service: "whalerein_cloud".to_owned(),
            default_host: Some("host-cloud".to_owned()),
            hosts: vec![HostInfo {
                host_id: "host-cloud".to_owned(),
                display_name: "Cloud Host".to_owned(),
                online: true,
                ..HostInfo::default()
            }],
            cloud: CloudSnapshot {
                account: Some(cloud_account("a")),
                ..CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        let snap = state.shell.snapshot();
        assert_eq!(snap.hosts.len(), 1);
        assert!(!snap.hosts[0].paired_locally);
        assert!(snap.hosts[0].in_cloud_directory);

        let load = state.session_list.begin_load("host-cloud");
        state.session_list.apply_page(
            load,
            "host-cloud",
            &SessionList {
                sessions: vec![summary("session-a")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        let session = SessionRef::new("host-cloud", "session-a");
        state.conversation.open(&session);
        state
            .session_management
            .set_scope("host-cloud", Some("session-a"));
        let agents_load = state.session_management.begin_agents("host-cloud");
        state
            .session_management
            .apply_agents(agents_load, "host-cloud", Vec::new());
        state
            .attachments
            .begin_download(&session, "att-1", "file.txt", "text/plain");
        // An in-flight session load started under account A must be fenced by
        // the switch.
        let late_load = state.session_list.begin_load("host-cloud");

        // Switch A -> B. Shared::mutate owns Host reconciliation in
        // production; this store-level test applies the same sibling clear.
        state.mutate_cloud(|cloud| cloud.account(cloud_account("b")));
        state.clear_hosts_from_stores(&["host-cloud".to_owned()]);

        let after_b = state.shell.snapshot();
        assert!(after_b.hosts.is_empty());
        assert!(after_b.default_host.is_none());
        assert_eq!(
            after_b.default_host_reset_reason.as_deref(),
            Some("account_changed")
        );
        assert!(state.session_list.snapshot().rows.is_empty());
        assert!(state.conversation.snapshot().session.is_none());
        assert!(state.session_management.snapshot().host_id.is_empty());
        assert!(state
            .session_management
            .snapshot()
            .agents_host_id
            .is_empty());
        assert!(state.attachments.snapshot().transfers.is_empty());

        // Late session load from account A cannot repopulate account B.
        state.session_list.apply_page(
            late_load,
            "host-cloud",
            &SessionList {
                sessions: vec![summary("stale-a")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        assert!(state.session_list.snapshot().rows.is_empty());

        // Switch B -> A does not resurrect A's cached rows before a fresh load.
        state.mutate_cloud(|cloud| cloud.account(cloud_account("a")));
        assert!(state.shell.snapshot().hosts.is_empty());
        assert!(state.session_list.snapshot().rows.is_empty());

        // Selecting a new default Host clears the reset notice.
        state.shell.set_default_host(Some("host-new".to_owned()));
        assert!(state.shell.snapshot().default_host_reset_reason.is_none());
    }

    #[test]
    fn local_only_hosts_survive_cloud_sign_in_switch_and_sign_out() {
        use crate::app_state::snapshot::{CloudDirectoryHostEntry, CloudSnapshot};

        let mut state = AppState::default();
        // Standalone instance with a locally paired Host that also appears in
        // the Cloud directory.
        state.shell.apply(ShellStatus {
            paired: true,
            signed_in: true,
            service: "standalone".to_owned(),
            default_host: Some("host-local".to_owned()),
            hosts: vec![HostInfo {
                host_id: "host-local".to_owned(),
                display_name: "Local Host".to_owned(),
                online: true,
                ..HostInfo::default()
            }],
            cloud: CloudSnapshot {
                account: Some(cloud_account("a")),
                directory: vec![CloudDirectoryHostEntry {
                    host_id: "host-local".to_owned(),
                    ..CloudDirectoryHostEntry::default()
                }],
                ..CloudSnapshot::default()
            },
            ..ShellStatus::default()
        });
        let before = state.shell.snapshot();
        assert!(before.hosts[0].paired_locally);
        assert!(before.hosts[0].in_cloud_directory);

        let load = state.session_list.begin_load("host-local");
        state.session_list.apply_page(
            load,
            "host-local",
            &SessionList {
                sessions: vec![summary("session-local")],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        let session = SessionRef::new("host-local", "session-local");
        state.conversation.open(&session);
        state
            .session_management
            .set_scope("host-local", Some("session-local"));
        state
            .attachments
            .begin_download(&session, "att-local", "a.txt", "text/plain");

        // Switch account A -> B, then sign out.
        state.mutate_cloud(|cloud| cloud.account(cloud_account("b")));
        let after_switch = state.shell.snapshot();
        assert_eq!(after_switch.hosts.len(), 1);
        assert!(after_switch.hosts[0].paired_locally);
        assert!(!after_switch.hosts[0].in_cloud_directory);
        assert_eq!(after_switch.default_host.as_deref(), Some("host-local"));
        assert!(after_switch.default_host_reset_reason.is_none());
        assert_eq!(state.session_list.snapshot().rows.len(), 1);
        assert_eq!(
            state.conversation.snapshot().session.as_ref(),
            Some(&session)
        );
        assert_eq!(state.session_management.snapshot().host_id, "host-local");
        assert_eq!(state.attachments.snapshot().transfers.len(), 1);

        state.mutate_cloud(|cloud| cloud.signed_out(false));
        let after_signout = state.shell.snapshot();
        assert_eq!(after_signout.hosts.len(), 1);
        assert_eq!(after_signout.default_host.as_deref(), Some("host-local"));
        assert!(after_signout.default_host_reset_reason.is_none());
        assert_eq!(state.session_list.snapshot().rows.len(), 1);
        assert_eq!(
            state.conversation.snapshot().session.as_ref(),
            Some(&session)
        );
    }
}
