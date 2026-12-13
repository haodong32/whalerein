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
}

impl AppState {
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
