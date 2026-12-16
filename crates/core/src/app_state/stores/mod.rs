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
            self.shell.cloud_account_generation(),
        )
    }

    /// Advance the identity epoch and drop every identity-scoped projection in
    /// one transition.
    ///
    /// The exhaustive destructuring makes classifying a newly added store a
    /// compile error instead of a silently missed reset hook.
    pub(crate) fn reset_identity(&mut self) {
        self.identity_epoch = self.identity_epoch.advance();
        let AppState {
            shell,
            session_list,
            conversation,
            session_management,
            attachments,
            diagnostics,
            identity_epoch: _,
        } = self;
        shell.reset_identity();
        session_list.reset_identity();
        conversation.close();
        session_management.reset_identity();
        attachments.reset_identity();
        // Diagnostics holds one redacted capture chosen by the user, not a
        // signed-in projection, so an identity reset leaves it intact.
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
        state.session_list.apply(
            load,
            "host",
            &SessionList {
                sessions: vec![summary("session")],
                source: "remote".to_owned(),
                complete: true,
            },
            &std::collections::HashMap::new(),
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
}
