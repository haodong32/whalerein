//! Unified `/` and `@` composer completion projection (Phase 2 Loop 2).

use serde::{Deserialize, Serialize};

/// Which trigger opened the completion popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppCompletionTrigger {
    Slash,
    At,
}

/// Availability of the completion source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppCompletionStatus {
    /// Items are current for the query.
    #[default]
    Ready,
    /// A catalog or workspace search is in flight.
    Loading,
    /// The Host is confirmed offline; the picker must not promise remote items.
    HostOffline,
}

/// What committing one completion item does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppCompletionItemKind {
    Command,
    Skill,
    RemoteFile,
    RemoteDirectory,
}

/// One selectable completion row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppCompletionItem {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    /// Server trigger token such as `/review`; empty for remote entries.
    #[serde(default)]
    pub trigger_name: String,
    pub kind: AppCompletionItemKind,
    /// Zero-argument command that runs immediately on commit.
    #[serde(default)]
    pub instant: bool,
    /// Canonical Host path for remote entries.
    #[serde(default)]
    pub path: Option<String>,
}

/// One composer completion popup state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ComposerCompletionSnapshot {
    pub trigger: AppCompletionTrigger,
    pub query: String,
    /// UTF-16 offset of the trigger character to replace.
    pub replace_start_utf16: u32,
    /// UTF-16 offset of the caret to replace.
    pub replace_end_utf16: u32,
    pub status: AppCompletionStatus,
    #[serde(default)]
    pub items: Vec<AppCompletionItem>,
    /// The Session Host advertises `HostCapabilities.remote_fs_browse`.
    #[serde(default)]
    pub can_browse_host: bool,
}

/// One recognized inline token inside the composer draft (such as a leading
/// `/command` or `/skill` matched against the owning Agent's catalog).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppDraftInlineToken {
    pub start_utf16: u32,
    pub end_utf16: u32,
    pub kind: AppCompletionItemKind,
}
