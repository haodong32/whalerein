//! Remote Host filesystem browser projection (Phase 2 Loop 1).
//!
//! The picker renders one immutable snapshot. Every path, breadcrumb and
//! selection decision is made by Core so iOS never splits a Host path by `/`
//! (Windows Hosts use `\`, drive letters and UNC roots).

use serde::{Deserialize, Serialize};

use crate::app_state::error::ErrorCode;

/// What the browser is picking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppRemoteBrowserMode {
    /// Multi-select file/folder references.
    #[default]
    MultiSelectReference,
    /// Pick exactly one directory (session working directory).
    SingleDirectory,
}

/// Entry point the browser starts from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppRemoteBrowserAnchor {
    #[default]
    Workspace,
    Home,
    Recent,
}

/// Directory filter applied by Core to the cached listing.
///
/// The Host is asked for every entry (hidden included, filter `ALL`) and Core
/// applies the filter locally, so toggling it never costs a round trip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppRemoteBrowserFilter {
    #[default]
    All,
    Images,
    Directories,
}

/// Load state of the current listing or search.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppRemoteBrowserLoadState {
    #[default]
    Idle,
    Loading,
    /// `truncated_total` is the Host's full match count when the page stopped
    /// at its entry bound.
    Loaded {
        truncated_total: Option<u32>,
    },
    Offline {
        message: String,
    },
    PermissionDenied {
        message: String,
    },
    Failed {
        message: String,
    },
}

/// Filesystem kind of one Host entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppRemoteEntryKind {
    Directory,
    File,
    Image,
}

/// One resolved breadcrumb of the current directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppPathBreadcrumb {
    pub name: String,
    pub full_path: String,
}

/// One Host directory entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppRemoteBrowserEntry {
    pub name: String,
    pub full_path: String,
    /// Path relative to the requested root, when the Host supplied one.
    #[serde(default)]
    pub relative_path: String,
    pub kind: AppRemoteEntryKind,
    #[serde(default)]
    pub is_hidden: bool,
    #[serde(default)]
    pub size_bytes: u64,
}

/// One Host filesystem browser projection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct RemoteBrowserSnapshot {
    pub revision: u64,
    pub host_id: String,
    pub host_name: String,
    pub mode: AppRemoteBrowserMode,
    pub anchor: AppRemoteBrowserAnchor,
    pub current_path: String,
    pub home_path: Option<String>,
    pub workspace_path: Option<String>,
    /// Structured breadcrumbs derived by Core from the canonical Host path.
    #[serde(default)]
    pub breadcrumbs: Vec<AppPathBreadcrumb>,
    #[serde(default)]
    pub recent_paths: Vec<String>,
    pub load_state: AppRemoteBrowserLoadState,
    #[serde(default)]
    pub entries: Vec<AppRemoteBrowserEntry>,
    /// Sorted, cross-directory persistent selection.
    #[serde(default)]
    pub selected_paths: Vec<String>,
    #[serde(default)]
    pub search_query: String,
    #[serde(default)]
    pub filter: AppRemoteBrowserFilter,
    /// Host advertises `HostCapabilities.remote_fs_mkdir`.
    #[serde(default)]
    pub can_create_folder: bool,
    /// True when the Host returned a `next_cursor` for the current directory.
    #[serde(default)]
    pub has_more: bool,
    /// True while `RemoteBrowserLoadMore` is in flight.
    #[serde(default)]
    pub loading_more: bool,
    /// True while an in-place refresh or search is in flight over an already
    /// loaded listing (keeps the list mounted instead of replacing it with a
    /// full-screen loading state).
    #[serde(default)]
    pub refreshing: bool,
    /// Typed error from the last failed `RemoteBrowserLoadMore` attempt, when
    /// any. Cleared on the next load, refresh, or successful continuation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load_more_error: Option<ErrorCode>,
}

/// Normalize a browsed or entered Host path for display by trimming surrounding
/// whitespace and trailing path separators while preserving filesystem roots
/// (`/` and Windows drive roots like `C:\`).
pub fn normalize_remote_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= 1 {
        return trimmed.to_owned();
    }
    let mut normalized = trimmed;
    while normalized.chars().count() > 1 {
        let Some(last) = normalized.chars().last() else {
            break;
        };
        if last != '/' && last != '\\' {
            break;
        }
        if last == '\\' && normalized.ends_with(":\\") {
            break;
        }
        if last == '/' && normalized.ends_with(":/") {
            break;
        }
        normalized = &normalized[..normalized.len() - last.len_utf8()];
    }
    normalized.to_owned()
}

/// Primary display name for a Host folder path across both POSIX and Windows
/// separator families, falling back to the normalized path itself for a
/// filesystem root.
pub fn remote_path_display_name(raw: &str) -> String {
    let normalized = normalize_remote_path(raw);
    let stripped = normalized.trim_matches(['/', '\\']);
    if stripped.is_empty() || stripped.ends_with(':') {
        return normalized;
    }
    path_leaf(&normalized)
}

/// Leaf name of one Host path, for `@` completion token replacement.
pub(crate) fn path_leaf(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return path.to_owned();
    }
    trimmed
        .rsplit_once(['/', '\\'])
        .map(|(_, leaf)| leaf)
        .filter(|leaf| !leaf.is_empty())
        .unwrap_or(trimmed)
        .to_owned()
}

/// True when `path` is `parent` or below it. Both must be absolute forms of the
/// same separator family; a cross-platform comparison deliberately says no.
pub(crate) fn path_is_under(parent: &str, path: &str) -> bool {
    if parent.is_empty() || path.is_empty() {
        return false;
    }
    if path == parent {
        return true;
    }
    let separator = if parent.contains('\\') { '\\' } else { '/' };
    let parent = parent.trim_end_matches(['/', '\\']);
    match path.strip_prefix(parent) {
        Some(rest) => rest.starts_with(separator) || rest.starts_with(['/', '\\']),
        None => false,
    }
}

/// Derive structured breadcrumbs from one canonical Host path.
///
/// Supports POSIX (`/a/b`), Windows drive paths (`C:\a\b`) and UNC roots
/// (`\\server\share\a`). Relative inputs degrade to segment progressions so a
/// Host that answers with a non-canonical path never panics the picker.
pub fn breadcrumbs_for(path: &str) -> Vec<AppPathBreadcrumb> {
    let path = path.trim();
    if path.is_empty() {
        return Vec::new();
    }
    // A drive prefix is the Windows family even when the rest of the path was
    // joined with forward slashes.
    let windows = path.contains('\\')
        || matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic());
    if windows {
        windows_breadcrumbs(path)
    } else {
        posix_breadcrumbs(path)
    }
}

fn posix_breadcrumbs(path: &str) -> Vec<AppPathBreadcrumb> {
    let absolute = path.starts_with('/');
    let mut breadcrumbs = Vec::new();
    if absolute {
        breadcrumbs.push(AppPathBreadcrumb {
            name: "/".to_owned(),
            full_path: "/".to_owned(),
        });
    }
    let mut current = String::new();
    for segment in path.split('/').filter(|segment| !segment.is_empty()) {
        if current.is_empty() {
            if absolute {
                current.push('/');
            }
            current.push_str(segment);
        } else {
            current.push('/');
            current.push_str(segment);
        }
        breadcrumbs.push(AppPathBreadcrumb {
            name: segment.to_owned(),
            full_path: current.clone(),
        });
    }
    breadcrumbs
}

fn windows_breadcrumbs(path: &str) -> Vec<AppPathBreadcrumb> {
    let mut breadcrumbs = Vec::new();
    let normalized = path.replace('/', "\\");
    let unc = normalized.starts_with("\\\\");
    let (root_name, root_path, mut current) = if unc {
        let mut segments = normalized
            .trim_start_matches('\\')
            .split('\\')
            .filter(|segment| !segment.is_empty());
        let server = segments.next().unwrap_or_default();
        let share = segments.next().unwrap_or_default();
        if server.is_empty() {
            return breadcrumbs;
        }
        let mut root = format!("\\\\{server}");
        if !share.is_empty() {
            root.push('\\');
            root.push_str(share);
        }
        let name = root.clone();
        (name, root.clone(), root)
    } else if let Some(drive) = windows_drive(normalized.as_str()) {
        let root = format!("{drive}:\\");
        (format!("{drive}:"), root.clone(), root.clone())
    } else {
        (String::new(), String::new(), String::new())
    };
    if !root_path.is_empty() {
        breadcrumbs.push(AppPathBreadcrumb {
            name: root_name,
            full_path: root_path.clone(),
        });
    }
    // The UNC root swallows `\\server\share`; a drive root swallows `C:`.
    let rest = if unc {
        let trimmed = normalized.trim_start_matches('\\');
        let mut separators = 0usize;
        let mut offset = trimmed.len();
        for (index, character) in trimmed.char_indices() {
            if character == '\\' {
                separators += 1;
                if separators == 2 {
                    offset = index + character.len_utf8();
                    break;
                }
            }
        }
        trimmed.get(offset..).unwrap_or_default()
    } else if root_path.is_empty() {
        normalized.as_str()
    } else {
        normalized.get(2..).unwrap_or_default()
    };
    for segment in rest.split('\\').filter(|segment| !segment.is_empty()) {
        if current.is_empty() {
            current = segment.to_owned();
        } else if current.ends_with('\\') {
            current.push_str(segment);
        } else {
            current.push('\\');
            current.push_str(segment);
        }
        breadcrumbs.push(AppPathBreadcrumb {
            name: segment.to_owned(),
            full_path: current.clone(),
        });
    }
    breadcrumbs
}

/// Windows drive letter of an absolute drive path.
fn windows_drive(path: &str) -> Option<char> {
    let mut chars = path.chars();
    let drive = chars.next()?;
    if !drive.is_ascii_alphabetic() || chars.next()? != ':' {
        return None;
    }
    Some(drive.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(breadcrumbs: &[AppPathBreadcrumb]) -> Vec<(&str, &str)> {
        breadcrumbs
            .iter()
            .map(|breadcrumb| (breadcrumb.name.as_str(), breadcrumb.full_path.as_str()))
            .collect()
    }

    #[test]
    fn posix_breadcrumbs_keep_the_root_and_every_segment() {
        assert_eq!(
            flat(&breadcrumbs_for("/")),
            vec![("/", "/")],
            "the root alone is one breadcrumb"
        );
        assert_eq!(
            flat(&breadcrumbs_for("/work/whalerein/")),
            vec![
                ("/", "/"),
                ("work", "/work"),
                ("whalerein", "/work/whalerein")
            ],
            "a trailing separator must not create an empty segment"
        );
        assert_eq!(
            flat(&breadcrumbs_for("relative/dir")),
            vec![("relative", "relative"), ("dir", "relative/dir")],
            "a relative Host path still projects segment progressions"
        );
        assert!(breadcrumbs_for("   ").is_empty());
    }

    #[test]
    fn windows_breadcrumbs_support_drive_letters_and_unc_roots() {
        assert_eq!(
            flat(&breadcrumbs_for(r"C:\Users\me\project")),
            vec![
                ("C:", r"C:\"),
                ("Users", r"C:\Users"),
                ("me", r"C:\Users\me"),
                ("project", r"C:\Users\me\project"),
            ]
        );
        assert_eq!(
            flat(&breadcrumbs_for(r"C:\")),
            vec![("C:", r"C:\")],
            "a drive root has no extra segment"
        );
        assert_eq!(
            flat(&breadcrumbs_for(r"\\server\share\alpha")),
            vec![
                (r"\\server\share", r"\\server\share"),
                ("alpha", r"\\server\share\alpha"),
            ]
        );
        assert_eq!(
            flat(&breadcrumbs_for(r"C:/Users/me")),
            vec![
                ("C:", r"C:\"),
                ("Users", r"C:\Users"),
                ("me", r"C:\Users\me"),
            ],
            "mixed separators normalize to the Windows family"
        );
    }

    #[test]
    fn path_leaf_and_containment_follow_the_separator_family() {
        assert_eq!(path_leaf("/work/whalerein/"), "whalerein");
        assert_eq!(path_leaf(r"C:\Users\me\file.txt"), "file.txt");
        assert_eq!(path_leaf("/"), "/");
        assert_eq!(path_leaf("single"), "single");
        assert_eq!(
            normalize_remote_path("  /work/whalerein/  "),
            "/work/whalerein"
        );
        assert_eq!(normalize_remote_path("/"), "/");
        assert_eq!(
            normalize_remote_path(r"C:\Users\a\Documents\"),
            r"C:\Users\a\Documents"
        );
        assert_eq!(normalize_remote_path(r"C:\"), r"C:\");
        assert_eq!(remote_path_display_name("/Users/a/Documents"), "Documents");
        assert_eq!(remote_path_display_name("/"), "/");
        assert_eq!(
            remote_path_display_name(r"C:\Users\a\Documents\"),
            "Documents"
        );
        assert_eq!(remote_path_display_name(r"C:\"), r"C:\");

        assert!(path_is_under("/work", "/work"));
        assert!(path_is_under("/work", "/work/alpha"));
        assert!(!path_is_under("/work", "/workshop"));
        assert!(!path_is_under("/work", "/other/alpha"));
        assert!(!path_is_under("", "/work"));
        assert!(path_is_under(r"C:\work", r"C:\work\alpha"));
        assert!(!path_is_under(r"C:\work", "/work/alpha"));
    }
}
