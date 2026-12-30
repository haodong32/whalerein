//! Remote Host filesystem and composer command catalog domain types.
//!
//! These are the stable Core-facing projections of the additive Phase 2 wire
//! families (`ListDirectory`, `SearchWorkspaceFiles`, `CreateDirectory`,
//! `ListComposerCommands`); proto types never leave this boundary.

use serde::{Deserialize, Serialize};

/// Kind of one Host filesystem entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteEntryKind {
    Directory,
    File,
    Image,
}

impl RemoteEntryKind {
    /// Display-only projection used by the app-state layer.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::File => "file",
            Self::Image => "image",
        }
    }
}

impl From<whalerein_proto::RemoteEntryKind> for RemoteEntryKind {
    fn from(value: whalerein_proto::RemoteEntryKind) -> Self {
        match value {
            whalerein_proto::RemoteEntryKind::Directory => Self::Directory,
            whalerein_proto::RemoteEntryKind::Image => Self::Image,
            // The unspecified value is projected as a plain file: a Host that
            // cannot classify an entry must never be treated as a directory.
            whalerein_proto::RemoteEntryKind::File
            | whalerein_proto::RemoteEntryKind::Unspecified => Self::File,
        }
    }
}

/// One Host filesystem entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDirEntry {
    pub name: String,
    pub full_path: String,
    pub relative_path: String,
    pub kind: RemoteEntryKind,
    pub is_hidden: bool,
    pub size_bytes: u64,
}

impl From<whalerein_proto::RemoteFsEntry> for RemoteDirEntry {
    fn from(value: whalerein_proto::RemoteFsEntry) -> Self {
        Self {
            name: value.name,
            full_path: value.full_path,
            relative_path: value.relative_path,
            kind: RemoteEntryKind::from(
                whalerein_proto::RemoteEntryKind::try_from(value.kind)
                    .unwrap_or(whalerein_proto::RemoteEntryKind::Unspecified),
            ),
            is_hidden: value.is_hidden,
            size_bytes: value.size_bytes,
        }
    }
}

/// One directory page plus the Host's full match count.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirectoryPage {
    pub canonical_path: String,
    pub home_path: String,
    pub parent_path: Option<String>,
    pub entries: Vec<RemoteDirEntry>,
    pub total_count: u32,
    pub truncated: bool,
    pub next_cursor: Option<String>,
}

impl From<whalerein_proto::DirectoryListing> for DirectoryPage {
    fn from(value: whalerein_proto::DirectoryListing) -> Self {
        Self {
            canonical_path: value.canonical_path,
            home_path: value.home_path,
            parent_path: value.parent_path,
            entries: value.entries.into_iter().map(Into::into).collect(),
            total_count: value.total_count,
            truncated: value.truncated,
            next_cursor: value.next_cursor.filter(|cursor| !cursor.is_empty()),
        }
    }
}

/// One bounded workspace search page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceSearchPage {
    pub canonical_root: String,
    pub entries: Vec<RemoteDirEntry>,
    pub truncated: bool,
}

impl From<whalerein_proto::WorkspaceSearchResult> for WorkspaceSearchPage {
    fn from(value: whalerein_proto::WorkspaceSearchResult) -> Self {
        Self {
            canonical_root: value.canonical_root,
            entries: value.entries.into_iter().map(Into::into).collect(),
            truncated: value.truncated,
        }
    }
}

/// Optional remote filesystem and composer capability advertisement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RemoteFsCapabilities {
    pub browse: bool,
    pub mkdir: bool,
    pub file_attachments: bool,
    pub composer_commands: bool,
}

impl From<&whalerein_proto::HostCapabilities> for RemoteFsCapabilities {
    fn from(value: &whalerein_proto::HostCapabilities) -> Self {
        Self {
            browse: value.remote_fs_browse,
            mkdir: value.remote_fs_mkdir,
            file_attachments: value.file_attachments,
            composer_commands: value.composer_commands,
        }
    }
}

/// Kind of one `/` catalog entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComposerCommandKind {
    Command,
    Skill,
}

impl From<whalerein_proto::ComposerCommandKind> for ComposerCommandKind {
    fn from(value: whalerein_proto::ComposerCommandKind) -> Self {
        match value {
            whalerein_proto::ComposerCommandKind::Skill => Self::Skill,
            whalerein_proto::ComposerCommandKind::Command
            | whalerein_proto::ComposerCommandKind::Unspecified => Self::Command,
        }
    }
}

/// One `/` command or skill the owning Agent advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerCommandInfo {
    pub id: String,
    /// Trigger including the leading slash (`/review`).
    pub trigger_name: String,
    pub description: String,
    pub kind: ComposerCommandKind,
    pub instant: bool,
}

impl From<whalerein_proto::ComposerCommandEntry> for ComposerCommandInfo {
    fn from(value: whalerein_proto::ComposerCommandEntry) -> Self {
        Self {
            id: value.id,
            trigger_name: value.trigger_name,
            description: value.description,
            kind: ComposerCommandKind::from(
                whalerein_proto::ComposerCommandKind::try_from(value.kind)
                    .unwrap_or(whalerein_proto::ComposerCommandKind::Unspecified),
            ),
            instant: value.instant,
        }
    }
}

// ---------------------------------------------------------------------------
// Outgoing local attachment payload (Phase 2 Loop 3)
// ---------------------------------------------------------------------------

/// Maximum image attachments per prompt.
pub const MAX_ATTACHMENT_IMAGES: usize = 5;
/// Maximum bytes of one downsampled image.
pub const MAX_ATTACHMENT_IMAGE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum combined bytes of the images of one prompt.
pub const MAX_ATTACHMENT_IMAGE_TOTAL_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum general local files per prompt.
pub const MAX_ATTACHMENT_FILES: usize = 5;
/// Maximum size of one relay-uploaded file (single Access relay object).
pub const MAX_RELAY_ATTACHMENT_BYTES: u64 = 15 * 1024 * 1024;
/// Maximum size of one inline file on the Direct/Standalone path.
pub const MAX_INLINE_ATTACHMENT_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum combined bytes of the inline files of one Direct/Standalone prompt.
pub const MAX_INLINE_ATTACHMENT_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
/// AEAD associated data shared with the Host for uploaded file objects.
pub const UPLOAD_OBJECT_AAD: &[u8] = b"whalerein/upload/v1";

/// True when one media type is delivered as an inline image.
pub fn is_image_media_type(media_type: &str) -> bool {
    media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .starts_with("image/")
}

/// One staged local attachment of an outgoing prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingAttachment {
    /// Stable client identity of the staged item.
    pub id: String,
    pub name: String,
    pub media_type: String,
    /// Absolute app-private staging path; Core reads the bytes at send time.
    pub staging_path: String,
    /// Declared size the shell validated when staging the file.
    pub size_bytes: u64,
    /// Images travel through `SendMessage.images`; files are uploaded or inlined.
    pub image: bool,
}

/// One remote Host path reference carried by a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingRemoteRef {
    pub path: String,
    pub directory: bool,
}

/// Complete outgoing attachment payload of one prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutgoingMessageAttachments {
    pub local: Vec<OutgoingAttachment>,
    pub remote_refs: Vec<OutgoingRemoteRef>,
}

impl OutgoingMessageAttachments {
    pub fn is_empty(&self) -> bool {
        self.local.is_empty() && self.remote_refs.is_empty()
    }
}
