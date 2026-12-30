//! Composer draft attachment projections (Phase 2 Loop 3).

use serde::{Deserialize, Serialize};

use super::AppRemoteEntryKind;

/// Origin of one staged local upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppDraftLocalUploadKind {
    Photo,
    Camera,
    /// General local file (PDF, log, archive, ...).
    File,
}

impl AppDraftLocalUploadKind {
    /// Images travel through `SendMessage.images`, files through the file
    /// attachment path.
    pub fn is_image(self) -> bool {
        matches!(self, Self::Photo | Self::Camera)
    }
}

/// Per-item upload progress of one staged local file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppDraftUploadState {
    /// The shell copied the bytes into its staging directory.
    Staged,
    /// Core is sealing and publishing the item.
    Uploading,
    /// The item reached Access or was attached inline.
    Uploaded,
    /// The item could not be uploaded; the draft keeps it and the error.
    Failed,
}

/// One staged local attachment of the composer draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppDraftLocalUpload {
    pub id: String,
    pub name: String,
    pub media_type: String,
    pub size_bytes: u64,
    pub kind: AppDraftLocalUploadKind,
    /// Absolute app-private staging path owned by the shell.
    pub staging_path: String,
    #[serde(default)]
    pub thumbnail_path: Option<String>,
    pub upload_state: AppDraftUploadState,
    /// Stable failure code while `upload_state` is `Failed`.
    #[serde(default)]
    pub error: Option<String>,
}

/// One remote Host path referenced by the composer draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppDraftRemoteRef {
    pub id: String,
    pub host_name: String,
    /// Path rendered in the draft tray.
    pub display_path: String,
    /// Canonical Host path forwarded on `SendMessage.remote_refs`.
    pub full_path: String,
    pub kind: AppRemoteEntryKind,
}
