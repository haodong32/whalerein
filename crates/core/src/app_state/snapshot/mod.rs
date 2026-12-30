//! Immutable, serializable view snapshots produced by the projection layer.
//!
//! Every platform shell renders these values directly. They are deliberately
//! flat, content-complete and free of Core or transport types so Swift, Kotlin
//! and the CLI cannot re-derive policy.

use serde::{Deserialize, Serialize};

use crate::app_state::error::AppError;

/// Host-qualified session identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct SessionRef {
    pub host_id: String,
    pub session_id: String,
}

impl SessionRef {
    pub fn new(host_id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            host_id: host_id.into(),
            session_id: session_id.into(),
        }
    }

    pub fn key(&self) -> crate::api::SessionKey {
        crate::api::SessionKey {
            host_id: self.host_id.clone(),
            session_id: self.session_id.clone(),
        }
    }

    pub fn scoped_id(&self) -> String {
        format!("{}/{}", self.host_id, self.session_id)
    }
}

/// Scoped identity of one exact committed message.
///
/// The opaque `source_locator` and `projection_id` are required to reconstruct
/// Core's history reference; the body is always read through Core history.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppMessageReference {
    pub session: SessionRef,
    pub message_id: String,
    pub source_locator: String,
    pub projection_id: String,
}

impl AppMessageReference {
    pub fn to_core(&self) -> Option<crate::history::MessageReference> {
        crate::history::MessageReference::new(
            self.session.key(),
            self.message_id.clone(),
            self.source_locator.clone(),
            self.projection_id.clone(),
        )
        .ok()
    }

    pub fn from_core(reference: &crate::history::MessageReference) -> Self {
        let session = reference.session();
        Self {
            session: SessionRef::new(session.host_id.clone(), session.session_id.clone()),
            message_id: reference.message_id().to_owned(),
            source_locator: reference.source_locator().to_owned(),
            projection_id: reference.projection_id().to_owned(),
        }
    }
}

/// Proof-backed outcome of following one retained send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppSendReply {
    /// No association or settlement evidence yet.
    Pending,
    /// The Source associated the exact submission with a canonical message.
    Committed { reference: AppMessageReference },
    /// The owning active work waits for evidenced input.
    InputRequired {
        /// Stable lowercase kinds: `approval`, `question` or `other`.
        kinds: Vec<String>,
        operation: String,
        session: SessionRef,
    },
    /// Evidence cannot bind the submission to one reply.
    Uncertain,
}

/// One exact history read projected for a settings-level reader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppMessageRead {
    pub reference: AppMessageReference,
    /// Canonical message content, when the read succeeded.
    pub message: Option<TimelineItem>,
    /// Stable failure code of the last read attempt.
    pub error: Option<AppError>,
}

/// Cached transcript evidence for cold-launch routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppCachedMessageEvidence {
    pub session: SessionRef,
    pub count: u32,
}

/// Which store snapshot a caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum StoreScope {
    Shell,
    SessionList,
    Conversation,
    SessionManagement,
    Attachments,
    Diagnostics,
    RemoteBrowser,
    All,
}

/// One store-scoped immutable snapshot.
///
/// Snapshots are carried inline so the FFI lowering stays a plain enum of
/// records; the variant size skew is accepted.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "store", content = "state", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum StoreSnapshot {
    Shell(ShellSnapshot),
    SessionList(SessionListSnapshot),
    Conversation(ConversationSnapshot),
    SessionManagement(SessionManagementSnapshot),
    Attachments(AttachmentsSnapshot),
    Diagnostics(DiagnosticsSnapshot),
    RemoteBrowser(RemoteBrowserSnapshot),
    All(AllStoresSnapshot),
}

impl StoreSnapshot {
    /// Store revision carried by this snapshot.
    pub fn revision(&self) -> u64 {
        match self {
            Self::Shell(snapshot) => snapshot.revision,
            Self::SessionList(snapshot) => snapshot.revision,
            Self::Conversation(snapshot) => snapshot.revision,
            Self::SessionManagement(snapshot) => snapshot.revision,
            Self::Attachments(snapshot) => snapshot.revision,
            Self::Diagnostics(snapshot) => snapshot.revision,
            Self::RemoteBrowser(snapshot) => snapshot.revision,
            Self::All(_) => 0,
        }
    }

    pub fn scope(&self) -> StoreScope {
        match self {
            Self::Shell(_) => StoreScope::Shell,
            Self::SessionList(_) => StoreScope::SessionList,
            Self::Conversation(_) => StoreScope::Conversation,
            Self::SessionManagement(_) => StoreScope::SessionManagement,
            Self::Attachments(_) => StoreScope::Attachments,
            Self::Diagnostics(_) => StoreScope::Diagnostics,
            Self::RemoteBrowser(_) => StoreScope::RemoteBrowser,
            Self::All(_) => StoreScope::All,
        }
    }
}

/// Every store in one document. Used by `snapshot(StoreScope::All)` and the
/// CLI `--json` envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AllStoresSnapshot {
    pub shell: ShellSnapshot,
    pub session_list: SessionListSnapshot,
    pub conversation: ConversationSnapshot,
    pub session_management: SessionManagementSnapshot,
    pub attachments: AttachmentsSnapshot,
    pub diagnostics: DiagnosticsSnapshot,
    #[serde(default)]
    pub remote_browser: RemoteBrowserSnapshot,
}

/// Coarse load state shared by every store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum LoadStatus {
    #[default]
    Idle,
    Loading,
    Ready,
    Failed,
}

impl LoadStatus {
    pub fn is_ready(self) -> bool {
        self == Self::Ready
    }

    pub fn is_loading(self) -> bool {
        self == Self::Loading
    }
}

/// Delivery mode offered by the composer. The projections use the same three
/// user-facing choices on every platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppDeliveryChoice {
    /// Native queue: run after the current turn.
    Queue,
    /// Start only when the source is idle.
    Send,
    /// Steer the running turn.
    Steer,
}

impl AppDeliveryChoice {
    pub fn core_mode(self) -> crate::api::DeliveryMode {
        match self {
            Self::Queue => crate::api::DeliveryMode::EnqueueAfterRun,
            Self::Send => crate::api::DeliveryMode::StartIfIdle,
            Self::Steer => crate::api::DeliveryMode::Steer,
        }
    }
}

mod activity;
mod completion;
mod conversation;
mod drafts;
mod kinds;
mod management;
mod push;
mod remote_browser;
mod sessions;
mod shell;
#[cfg(test)]
mod tests;

pub use activity::*;
pub use completion::*;
pub use conversation::*;
pub use drafts::*;
pub use kinds::*;
pub use management::*;
pub use push::*;
pub use remote_browser::*;
pub use sessions::*;
pub use shell::*;
