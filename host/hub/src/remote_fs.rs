//! Remote filesystem policy for Host path browsing and `@` workspace search.
//!
//! This module is pure filesystem policy: no transport or protobuf types live
//! here, so every rule is unit-testable against a temporary directory. The
//! transport router owns device authorization and maps these values onto the
//! wire messages.
//!
//! Privacy: a filename, directory path or search query is user content. Nothing
//! in this module logs; the router logs only counts, error classes and
//! durations.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Hard cap on directory entries inspected by one listing. A directory with
/// more entries reports `truncated = true` and a bounded `total_count`.
pub const SCAN_CAP: usize = 10_000;

/// Hard cap on files and directories visited by one recursive workspace
/// search. The search is breadth-first, so the cap keeps a pathological
/// workspace tree (or a very wide one) bounded in time and memory.
pub const SEARCH_VISIT_CAP: usize = 10_000;

/// Directory names the recursive `@` search never descends into. These are
/// build/vendor trees: they are huge, almost never what a user asks for, and
/// they frequently contain their own symlink cycles.
const PRUNED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "DerivedData",
    ".build",
    ".venv",
    "dist",
];

/// Extensions classified as an image on the wire. Comparison is ASCII
/// case-insensitive.
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "heic", "heif", "svg"];

/// One upper bound per remote filesystem family. The router resolves a request
/// limit through [`Self::list_limit`] / [`Self::search_limit`] so the Host
/// never returns an unbounded page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RemoteFsLimits {
    pub list_default: u32,
    pub list_max: u32,
    pub search_default: u32,
    pub search_max: u32,
}

impl Default for RemoteFsLimits {
    fn default() -> Self {
        Self {
            list_default: 200,
            list_max: 500,
            search_default: 20,
            search_max: 50,
        }
    }
}

impl RemoteFsLimits {
    /// Resolve a `ListDirectory.limit` request: zero means the default, and
    /// every value is clamped into `1..=list_max`.
    pub fn list_limit(&self, requested: u32) -> u32 {
        let limit = if requested == 0 {
            self.list_default
        } else {
            requested
        };
        limit.clamp(1, self.list_max.max(1))
    }

    /// Resolve a `SearchWorkspaceFiles.limit` request: zero means the default,
    /// and every value is clamped into `1..=search_max`.
    pub fn search_limit(&self, requested: u32) -> u32 {
        let limit = if requested == 0 {
            self.search_default
        } else {
            requested
        };
        limit.clamp(1, self.search_max.max(1))
    }
}

/// Wire-visible classification of one remote entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteEntryKindWire {
    Directory,
    File,
    Image,
}

/// One listed or searched filesystem entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryView {
    pub name: String,
    /// Absolute path in Host-native form.
    pub full_path: String,
    /// Path relative to the requested root or workspace. For a plain
    /// directory listing this is the entry name.
    pub relative_path: String,
    pub kind: RemoteEntryKindWire,
    pub is_hidden: bool,
    pub size_bytes: u64,
}

/// Requested directory filter. `All` still classifies images as
/// [`RemoteEntryKindWire::Image`] so the client can render thumbnails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteFilter {
    All,
    Images,
    Directories,
}

/// Resolved options for one directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListOptions {
    pub include_hidden: bool,
    pub filter: RemoteFilter,
    /// Page size; already resolved through [`RemoteFsLimits::list_limit`].
    pub limit: u32,
    /// Opaque pagination cursor from a previous [`DirectoryPage::next_cursor`].
    pub cursor: Option<String>,
}

/// Resolved options for one recursive workspace search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchOptions {
    pub include_hidden: bool,
    /// Page size; already resolved through [`RemoteFsLimits::search_limit`].
    pub limit: u32,
}

/// One page of a directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryPage {
    /// Canonical path of the listed directory.
    pub canonical_path: PathBuf,
    pub parent_path: Option<PathBuf>,
    pub entries: Vec<DirEntryView>,
    /// Number of matching entries observed before the page was cut or the scan
    /// cap was reached.
    pub total_count: u32,
    /// True when the listing is incomplete: the scan cap was reached or more
    /// entries matched than were returned.
    pub truncated: bool,
    /// Opaque continuation cursor for the next page, when more entries follow.
    pub next_cursor: Option<String>,
}

/// One page of a recursive workspace search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPage {
    /// Canonical path of the searched workspace root.
    pub canonical_root: PathBuf,
    pub entries: Vec<DirEntryView>,
    /// True when the visit budget was exhausted or more entries matched than
    /// were returned.
    pub truncated: bool,
}

/// Typed filesystem failure. The router maps these onto stable wire
/// `ErrorCode`s; the module itself never produces a transport error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteFsError {
    PermissionDenied,
    NotFound,
    Conflict,
    InvalidArgument,
    Io,
}

/// Host user home directory, or `None` when the environment does not expose
/// one.
pub fn resolve_home() -> Option<PathBuf> {
    home_from_environment()
}

/// Expand one user-supplied path into a filesystem path.
///
/// `""` maps to the Host home directory, as do `"~"` and `"~/..."`. When the
/// home directory is unknown the input is returned unchanged so the caller
/// receives a definite `not_found` instead of an invented path.
pub fn expand_path(input: &str) -> PathBuf {
    expand_path_with_home(input, home_from_environment().as_deref())
}

/// List one directory with the remote-browser rules.
pub fn list_directory(root: &Path, options: &ListOptions) -> Result<DirectoryPage, RemoteFsError> {
    list_directory_with_cap(root, options, SCAN_CAP)
}

/// Search one workspace recursively for entries matching `query`.
pub fn search_workspace(
    root: &Path,
    query: &str,
    options: &SearchOptions,
) -> Result<SearchPage, RemoteFsError> {
    search_workspace_with_cap(root, query, options, SEARCH_VISIT_CAP)
}

/// Create one directory below `parent`.
///
/// `name` must be exactly one path segment. The directory is created with
/// `create_dir` (never `create_dir_all`), so a missing or non-directory parent
/// is a typed failure instead of a partially created path tree.
pub fn create_directory(parent: &Path, name: &str) -> Result<PathBuf, RemoteFsError> {
    validate_path_argument(parent)?;
    validate_new_directory_name(name)?;
    let canonical = canonical_directory(parent)?;
    let created = canonical.join(name);
    fs::create_dir(&created).map_err(map_io)?;
    Ok(created)
}

/// One resolved existing Host path and its filesystem classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPath {
    pub path: PathBuf,
    pub kind: RemoteEntryKindWire,
}

/// Canonicalize one path that must already exist and classify it.
///
/// A vanished path is a typed `NotFound` so the prompt delivery can fail
/// closed instead of forwarding a stale reference to the Agent.
pub fn resolve_existing_path(path: &Path) -> Result<ResolvedPath, RemoteFsError> {
    validate_path_argument(path)?;
    let canonical = fs::canonicalize(path).map_err(map_io)?;
    let metadata = fs::metadata(&canonical).map_err(map_io)?;
    let kind = if metadata.is_dir() {
        RemoteEntryKindWire::Directory
    } else if metadata.is_file() {
        classify_file(
            canonical
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(""),
        )
    } else {
        // A socket, device or other special file is not a user document.
        return Err(RemoteFsError::NotFound);
    };
    Ok(ResolvedPath {
        path: canonical,
        kind,
    })
}

/// Validate one `CreateDirectory.name` path segment.
pub fn validate_new_directory_name(name: &str) -> Result<(), RemoteFsError> {
    if name.is_empty() || name.len() > 255 {
        return Err(RemoteFsError::InvalidArgument);
    }
    if name.contains(['/', '\\', '\0']) {
        return Err(RemoteFsError::InvalidArgument);
    }
    if name.chars().any(char::is_control) {
        return Err(RemoteFsError::InvalidArgument);
    }
    // A trailing dot is a Windows path segment that the filesystem silently
    // strips or rejects; "." and ".." are relative segments on every platform.
    if name.ends_with('.') {
        return Err(RemoteFsError::InvalidArgument);
    }
    Ok(())
}

/// Classify one file name by its image extension.
pub fn classify_file(name: &str) -> RemoteEntryKindWire {
    match Path::new(name).extension().and_then(|ext| ext.to_str()) {
        Some(extension)
            if IMAGE_EXTENSIONS
                .iter()
                .any(|image| extension.eq_ignore_ascii_case(image)) =>
        {
            RemoteEntryKindWire::Image
        }
        _ => RemoteEntryKindWire::File,
    }
}

fn home_from_environment() -> Option<PathBuf> {
    #[cfg(windows)]
    let keys = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let keys = ["HOME"];
    for key in keys {
        let Some(value) = std::env::var_os(key) else {
            continue;
        };
        let path = PathBuf::from(value);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    None
}

fn expand_path_with_home(input: &str, home: Option<&Path>) -> PathBuf {
    if input.is_empty() {
        return home.map(Path::to_path_buf).unwrap_or_default();
    }
    if input == "~" {
        return home
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = input.strip_prefix("~/") {
        return home
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(input));
    }
    #[cfg(windows)]
    if let Some(rest) = input.strip_prefix("~\\") {
        return home
            .map(|home| home.join(rest))
            .unwrap_or_else(|| PathBuf::from(input));
    }
    PathBuf::from(input)
}

fn list_directory_with_cap(
    root: &Path,
    options: &ListOptions,
    scan_cap: usize,
) -> Result<DirectoryPage, RemoteFsError> {
    validate_path_argument(root)?;
    let offset = parse_directory_cursor(options.cursor.as_deref())?;
    let canonical = canonical_directory(root)?;
    let limit = usize::try_from(options.limit).unwrap_or(usize::MAX);

    let mut matches: Vec<DirEntryView> = Vec::new();
    let mut scanned = 0usize;
    let mut capped = false;
    for entry in fs::read_dir(&canonical).map_err(map_io)? {
        scanned += 1;
        if scanned > scan_cap {
            capped = true;
            break;
        }
        // One unreadable or vanished entry must not fail the whole listing.
        let Ok(entry) = entry else {
            continue;
        };
        let Some(view) = entry_view(&entry) else {
            continue;
        };
        let wanted = match options.filter {
            RemoteFilter::All => true,
            RemoteFilter::Images => view.kind == RemoteEntryKindWire::Image,
            RemoteFilter::Directories => view.kind == RemoteEntryKindWire::Directory,
        };
        if !wanted || (view.is_hidden && !options.include_hidden) {
            continue;
        }
        matches.push(view);
    }

    sort_entries(&mut matches);
    let total = matches.len();
    let total_count = u32::try_from(total).unwrap_or(u32::MAX);
    let page_entries: Vec<DirEntryView> = matches.into_iter().skip(offset).take(limit).collect();
    let next_offset = offset.saturating_add(page_entries.len());
    let has_more_in_scan = limit > 0 && next_offset < total;
    let next_cursor = if has_more_in_scan {
        Some(format!("offset:{next_offset}"))
    } else {
        None
    };
    let truncated = capped || (offset == 0 && total > limit) || has_more_in_scan;
    Ok(DirectoryPage {
        parent_path: canonical.parent().map(Path::to_path_buf),
        canonical_path: canonical,
        entries: page_entries,
        total_count,
        truncated,
        next_cursor,
    })
}

fn parse_directory_cursor(cursor: Option<&str>) -> Result<usize, RemoteFsError> {
    let Some(raw) = cursor.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok(0);
    };
    let Some(digits) = raw.strip_prefix("offset:") else {
        return Err(RemoteFsError::InvalidArgument);
    };
    digits
        .parse::<usize>()
        .map_err(|_| RemoteFsError::InvalidArgument)
}

fn search_workspace_with_cap(
    root: &Path,
    query: &str,
    options: &SearchOptions,
    visit_cap: usize,
) -> Result<SearchPage, RemoteFsError> {
    validate_path_argument(root)?;
    if query.contains('\0') || query.chars().any(char::is_control) {
        return Err(RemoteFsError::InvalidArgument);
    }
    let canonical = canonical_directory(root)?;
    let query_lower = query.to_lowercase();
    let limit = usize::try_from(options.limit).unwrap_or(usize::MAX);

    let mut visited = 0usize;
    let mut budget_exhausted = false;
    let mut matches: Vec<ScoredEntry> = Vec::new();
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((canonical.clone(), 0));
    'walk: while let Some((directory, depth)) = queue.pop_front() {
        // An unreadable directory is skipped, not fatal: one permission error
        // deep in a tree must not blank the whole search.
        let Ok(reader) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in reader {
            visited += 1;
            if visited > visit_cap {
                budget_exhausted = true;
                break 'walk;
            }
            let Ok(entry) = entry else {
                continue;
            };
            // `DirEntry::file_type` never follows a symlink. A symlinked
            // directory is skipped entirely so the walk cannot escape the
            // workspace, loop on itself or leave the scanned subtree.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let is_directory = file_type.is_dir();
            if is_directory && is_pruned_directory(&name) {
                continue;
            }
            if !file_type.is_file() && !is_directory {
                continue;
            }
            let is_hidden = name.starts_with('.');
            if is_hidden && !options.include_hidden {
                continue;
            }
            let path = entry.path();
            let Ok(relative) = path.strip_prefix(&canonical) else {
                continue;
            };
            let Some(relative) = relative.to_str() else {
                continue;
            };
            if is_directory {
                queue.push_back((path.clone(), depth + 1));
            }
            let Some(score) = match_score(&name, relative, &query_lower) else {
                continue;
            };
            let Some(full_path) = path.to_str() else {
                continue;
            };
            let size_bytes = if is_directory {
                0
            } else {
                entry.metadata().map(|metadata| metadata.len()).unwrap_or(0)
            };
            matches.push(ScoredEntry {
                score,
                depth,
                relative: relative.to_owned(),
                view: DirEntryView {
                    name,
                    full_path: full_path.to_owned(),
                    relative_path: relative.to_owned(),
                    kind: if is_directory {
                        RemoteEntryKindWire::Directory
                    } else {
                        classify_file(
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or(""),
                        )
                    },
                    is_hidden,
                    size_bytes,
                },
            });
        }
    }

    matches.sort_by(|left, right| {
        left.score
            .cmp(&right.score)
            .then_with(|| left.depth.cmp(&right.depth))
            .then_with(|| {
                left.relative
                    .to_lowercase()
                    .cmp(&right.relative.to_lowercase())
            })
            .then_with(|| left.relative.cmp(&right.relative))
    });
    let truncated = budget_exhausted || matches.len() > limit;
    let entries = matches
        .into_iter()
        .take(limit)
        .map(|entry| entry.view)
        .collect();
    Ok(SearchPage {
        canonical_root: canonical,
        entries,
        truncated,
    })
}

struct ScoredEntry {
    score: u8,
    depth: usize,
    relative: String,
    view: DirEntryView,
}

fn entry_view(entry: &fs::DirEntry) -> Option<DirEntryView> {
    let name = entry.file_name().to_str()?.to_owned();
    let file_type = entry.file_type().ok()?;
    // A symlink is neither listed nor classified: following it would let a
    // listing present a target outside the requested directory.
    if file_type.is_symlink() {
        return None;
    }
    let kind = if file_type.is_dir() {
        RemoteEntryKindWire::Directory
    } else if file_type.is_file() {
        classify_file(&name)
    } else {
        return None;
    };
    let full_path = entry.path().to_str()?.to_owned();
    let size_bytes = if file_type.is_file() {
        entry.metadata().map(|metadata| metadata.len()).unwrap_or(0)
    } else {
        0
    };
    Some(DirEntryView {
        name: name.clone(),
        full_path,
        relative_path: name,
        kind,
        is_hidden: entry.file_name().to_string_lossy().starts_with('.'),
        size_bytes,
    })
}

fn sort_entries(entries: &mut [DirEntryView]) {
    entries.sort_by(|left, right| {
        let left_directory = left.kind == RemoteEntryKindWire::Directory;
        let right_directory = right.kind == RemoteEntryKindWire::Directory;
        right_directory
            .cmp(&left_directory)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.name.cmp(&right.name))
    });
}

fn is_pruned_directory(name: &str) -> bool {
    PRUNED_DIRECTORIES
        .iter()
        .any(|pruned| name.eq_ignore_ascii_case(pruned))
}

/// Score one candidate for the `@` search.
///
/// Lower is better: filename prefix, filename substring, filename subsequence,
/// then relative-path substring. The relative path always contains the file
/// name, so the last tier only matches a directory component.
fn match_score(name: &str, relative: &str, query_lower: &str) -> Option<u8> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let name_lower = name.to_lowercase();
    if name_lower.starts_with(query_lower) {
        return Some(0);
    }
    if name_lower.contains(query_lower) {
        return Some(1);
    }
    if is_subsequence(&name_lower, query_lower) {
        return Some(2);
    }
    if relative.to_lowercase().contains(query_lower) {
        return Some(3);
    }
    None
}

fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut haystack = haystack.chars();
    needle
        .chars()
        .all(|wanted| haystack.any(|candidate| candidate == wanted))
}

fn canonical_directory(path: &Path) -> Result<PathBuf, RemoteFsError> {
    let canonical = fs::canonicalize(path).map_err(map_io)?;
    let metadata = fs::metadata(&canonical).map_err(map_io)?;
    if !metadata.is_dir() {
        return Err(RemoteFsError::InvalidArgument);
    }
    Ok(canonical)
}

fn validate_path_argument(path: &Path) -> Result<(), RemoteFsError> {
    // A NUL byte can never reach the OS: it truncates the path at the syscall
    // boundary, so a caller could canonicalize a different directory than the
    // one it believes it validated.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        if path.as_os_str().as_bytes().contains(&0) {
            return Err(RemoteFsError::InvalidArgument);
        }
    }
    #[cfg(not(unix))]
    {
        if path.to_str().is_some_and(|value| value.contains('\0')) {
            return Err(RemoteFsError::InvalidArgument);
        }
    }
    Ok(())
}

fn map_io(error: io::Error) -> RemoteFsError {
    match error.kind() {
        io::ErrorKind::PermissionDenied => RemoteFsError::PermissionDenied,
        io::ErrorKind::NotFound => RemoteFsError::NotFound,
        io::ErrorKind::AlreadyExists => RemoteFsError::Conflict,
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => RemoteFsError::InvalidArgument,
        _ => RemoteFsError::Io,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn options(include_hidden: bool, filter: RemoteFilter, limit: u32) -> ListOptions {
        ListOptions {
            include_hidden,
            filter,
            limit,
            cursor: None,
        }
    }

    #[test]
    fn list_directory_paginates_deterministically_with_stateless_cursor() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
            write(&dir.path().join(name), b"x");
        }
        let page1 = list_directory(dir.path(), &options(false, RemoteFilter::All, 2)).unwrap();
        assert_eq!(names(&page1), vec!["a.txt", "b.txt"]);
        assert_eq!(page1.total_count, 5);
        assert!(page1.truncated);
        let cursor1 = page1.next_cursor.clone().expect("cursor after page 1");

        let page2 = list_directory(
            dir.path(),
            &ListOptions {
                cursor: Some(cursor1),
                ..options(false, RemoteFilter::All, 2)
            },
        )
        .unwrap();
        assert_eq!(names(&page2), vec!["c.txt", "d.txt"]);
        let cursor2 = page2.next_cursor.clone().expect("cursor after page 2");

        let page3 = list_directory(
            dir.path(),
            &ListOptions {
                cursor: Some(cursor2),
                ..options(false, RemoteFilter::All, 2)
            },
        )
        .unwrap();
        assert_eq!(names(&page3), vec!["e.txt"]);
        assert!(page3.next_cursor.is_none());

        let bad = list_directory(
            dir.path(),
            &ListOptions {
                cursor: Some("bogus".into()),
                ..options(false, RemoteFilter::All, 2)
            },
        );
        assert_eq!(bad, Err(RemoteFsError::InvalidArgument));
    }

    fn names(page: &DirectoryPage) -> Vec<String> {
        page.entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    #[test]
    fn limits_default_and_clamp() {
        let limits = RemoteFsLimits::default();
        assert_eq!(limits.list_limit(0), 200);
        assert_eq!(limits.list_limit(7), 7);
        assert_eq!(limits.list_limit(1), 1);
        assert_eq!(limits.list_limit(50_000), 500);
        assert_eq!(limits.search_limit(0), 20);
        assert_eq!(limits.search_limit(9), 9);
        assert_eq!(limits.search_limit(u32::MAX), 50);
        let tiny = RemoteFsLimits {
            list_default: 0,
            list_max: 0,
            search_default: 0,
            search_max: 0,
        };
        assert_eq!(tiny.list_limit(0), 1);
        assert_eq!(tiny.search_limit(0), 1);
    }

    #[test]
    fn expand_path_handles_home_and_absolute_input() {
        let home = PathBuf::from("/fixture/home");
        assert_eq!(expand_path_with_home("", Some(&home)), home);
        assert_eq!(expand_path_with_home("~", Some(&home)), home);
        assert_eq!(
            expand_path_with_home("~/Docs/a.txt", Some(&home)),
            home.join("Docs/a.txt")
        );
        assert_eq!(
            expand_path_with_home("/abs/path", Some(&home)),
            PathBuf::from("/abs/path")
        );
        assert_eq!(
            expand_path_with_home("relative/path", Some(&home)),
            PathBuf::from("relative/path")
        );
        // A named home is not expanded and stays a literal relative path.
        assert_eq!(
            expand_path_with_home("~other/path", Some(&home)),
            PathBuf::from("~other/path")
        );
        // Without a known home, nothing is invented.
        assert_eq!(expand_path_with_home("", None), PathBuf::new());
        assert_eq!(expand_path_with_home("~", None), PathBuf::from("~"));
        assert_eq!(expand_path_with_home("~/x", None), PathBuf::from("~/x"));
    }

    #[test]
    fn classify_file_is_case_insensitive_and_extension_based() {
        for name in [
            "a.png",
            "a.PNG",
            "photo.JpEg",
            "scan.webp",
            "motion.gif",
            "h.heic",
            "h.heif",
            "v.svg",
        ] {
            assert_eq!(
                classify_file(name),
                RemoteEntryKindWire::Image,
                "{name} must be an image"
            );
        }
        for name in [
            "notes.txt",
            "archive.tar.gz",
            "png",
            ".png",
            "a.png.txt",
            "photo",
        ] {
            assert_eq!(
                classify_file(name),
                RemoteEntryKindWire::File,
                "{name} must not be an image"
            );
        }
    }

    #[test]
    fn list_directory_sorts_directories_first_and_skips_symlinks() {
        let dir = tempdir();
        write(&dir.path().join("zeta.txt"), b"z");
        write(&dir.path().join("Alpha.txt"), b"a");
        write(&dir.path().join("beta.txt"), b"b");
        fs::create_dir(dir.path().join("delta")).unwrap();
        fs::create_dir(dir.path().join("Charlie")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("zeta.txt"), dir.path().join("link.txt"))
            .unwrap();
        let page = list_directory(dir.path(), &options(false, RemoteFilter::All, 100)).unwrap();
        assert_eq!(
            names(&page),
            ["Charlie", "delta", "Alpha.txt", "beta.txt", "zeta.txt"]
        );
        assert_eq!(page.total_count, 5);
        assert!(!page.truncated);
        assert_eq!(page.canonical_path, fs::canonicalize(dir.path()).unwrap());
        assert_eq!(
            page.parent_path,
            fs::canonicalize(dir.path())
                .unwrap()
                .parent()
                .map(Path::to_path_buf)
        );
        let alpha = page
            .entries
            .iter()
            .find(|entry| entry.name == "Alpha.txt")
            .unwrap();
        assert_eq!(alpha.relative_path, "Alpha.txt");
        assert_eq!(alpha.kind, RemoteEntryKindWire::File);
        assert_eq!(alpha.size_bytes, 1);
        assert!(!alpha.is_hidden);
        assert!(alpha.full_path.ends_with("Alpha.txt"));
        let directory = page
            .entries
            .iter()
            .find(|entry| entry.name == "Charlie")
            .unwrap();
        assert_eq!(directory.kind, RemoteEntryKindWire::Directory);
        assert_eq!(directory.size_bytes, 0);
    }

    #[test]
    fn list_directory_filters_images_directories_and_hidden_entries() {
        let dir = tempdir();
        write(&dir.path().join("a.png"), b"x");
        write(&dir.path().join("b.txt"), b"x");
        write(&dir.path().join(".hidden.png"), b"x");
        fs::create_dir(dir.path().join("nested")).unwrap();
        fs::create_dir(dir.path().join(".hidden-dir")).unwrap();

        let visible = list_directory(dir.path(), &options(false, RemoteFilter::All, 100)).unwrap();
        assert_eq!(names(&visible), ["nested", "a.png", "b.txt"]);
        assert_eq!(
            visible
                .entries
                .iter()
                .find(|entry| entry.name == ".hidden.png"),
            None
        );

        let hidden = list_directory(dir.path(), &options(true, RemoteFilter::All, 100)).unwrap();
        assert!(names(&hidden).contains(&".hidden-dir".to_owned()));
        assert!(names(&hidden).contains(&".hidden.png".to_owned()));
        assert!(
            hidden
                .entries
                .iter()
                .find(|entry| entry.name == ".hidden.png")
                .unwrap()
                .is_hidden
        );

        let images =
            list_directory(dir.path(), &options(false, RemoteFilter::Images, 100)).unwrap();
        assert_eq!(names(&images), ["a.png"]);
        assert_eq!(images.entries[0].kind, RemoteEntryKindWire::Image);

        let directories =
            list_directory(dir.path(), &options(false, RemoteFilter::Directories, 100)).unwrap();
        assert_eq!(names(&directories), ["nested"]);
    }

    #[test]
    fn list_directory_caps_the_scan_and_truncates_the_page() {
        let dir = tempdir();
        for index in 0..5 {
            write(&dir.path().join(format!("file-{index}.txt")), b"x");
        }
        let scan_capped =
            list_directory_with_cap(dir.path(), &options(false, RemoteFilter::All, 100), 3)
                .unwrap();
        assert!(scan_capped.truncated);
        assert_eq!(scan_capped.total_count, 3);
        assert_eq!(scan_capped.entries.len(), 3);

        let page_capped =
            list_directory(dir.path(), &options(false, RemoteFilter::All, 2)).unwrap();
        assert!(page_capped.truncated);
        assert_eq!(page_capped.total_count, 5);
        assert_eq!(page_capped.entries.len(), 2);

        let empty = list_directory(dir.path(), &options(false, RemoteFilter::All, 0)).unwrap();
        assert!(empty.truncated);
        assert_eq!(empty.total_count, 5);
        assert!(empty.entries.is_empty());
    }

    #[test]
    fn list_directory_maps_not_found_permission_and_non_directory() {
        let dir = tempdir();
        assert_eq!(
            list_directory(
                &dir.path().join("missing"),
                &options(false, RemoteFilter::All, 10)
            ),
            Err(RemoteFsError::NotFound)
        );
        let file = dir.path().join("plain.txt");
        write(&file, b"x");
        assert_eq!(
            list_directory(&file, &options(false, RemoteFilter::All, 10)),
            Err(RemoteFsError::InvalidArgument)
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let locked = dir.path().join("locked");
            fs::create_dir(&locked).unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            let denied = list_directory(&locked, &options(false, RemoteFilter::All, 10));
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            // Root ignores mode bits; only assert where the OS enforces them.
            if fs::read_dir(&locked).is_err() {
                assert_eq!(denied, Err(RemoteFsError::PermissionDenied));
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn list_directory_skips_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempdir();
        let invalid = OsStr::from_bytes(b"bad-\xff-name");
        fs::write(dir.path().join(invalid), b"x").unwrap();
        write(&dir.path().join("good.txt"), b"x");
        let page = list_directory(dir.path(), &options(true, RemoteFilter::All, 100)).unwrap();
        assert_eq!(names(&page), ["good.txt"]);
    }

    #[test]
    fn list_directory_rejects_nul_paths() {
        let nul = PathBuf::from("/tmp/bad\0path");
        assert_eq!(
            list_directory(&nul, &options(false, RemoteFilter::All, 10)),
            Err(RemoteFsError::InvalidArgument)
        );
        assert_eq!(
            create_directory(&nul, "child"),
            Err(RemoteFsError::InvalidArgument)
        );
    }

    #[test]
    fn create_directory_validates_one_segment_and_maps_conflicts() {
        let dir = tempdir();
        let parent = dir.path();
        let created = create_directory(parent, "new-folder").unwrap();
        assert_eq!(
            created,
            fs::canonicalize(parent).unwrap().join("new-folder")
        );
        assert!(created.is_dir());
        // "..hidden" is a legal hidden directory; only a trailing dot is not.
        assert!(create_directory(parent, "..hidden").unwrap().is_dir());

        assert_eq!(
            create_directory(parent, "new-folder"),
            Err(RemoteFsError::Conflict)
        );
        for invalid in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "bad\0name",
            "control\nname",
            "trailing.",
        ] {
            assert_eq!(
                create_directory(parent, invalid),
                Err(RemoteFsError::InvalidArgument),
                "{invalid:?} must be rejected"
            );
        }
        assert_eq!(
            create_directory(&parent.join("missing"), "child"),
            Err(RemoteFsError::NotFound)
        );
        let file = parent.join("plain.txt");
        write(&file, b"x");
        assert_eq!(
            create_directory(&file, "child"),
            Err(RemoteFsError::InvalidArgument)
        );
        assert_eq!(
            create_directory(parent, &"x".repeat(256)),
            Err(RemoteFsError::InvalidArgument)
        );
    }

    #[test]
    fn create_directory_does_not_create_missing_parents() {
        let dir = tempdir();
        assert_eq!(
            create_directory(&dir.path().join("missing-parent"), "child"),
            Err(RemoteFsError::NotFound)
        );
        assert!(!dir.path().join("missing-parent").exists());
    }

    fn search_tree() -> tempfile::TempDir {
        let dir = tempdir();
        write(&dir.path().join("README.md"), b"r");
        write(&dir.path().join("report.txt"), b"r");
        write(&dir.path().join("src/repair.rs"), b"r");
        write(&dir.path().join("src/nested/r-eport.md"), b"r");
        write(&dir.path().join("docs/my-report-final.txt"), b"r");
        write(&dir.path().join(".hidden-report.txt"), b"r");
        write(&dir.path().join("node_modules/report/index.js"), b"r");
        write(&dir.path().join("target/report.txt"), b"r");
        write(&dir.path().join(".git/report"), b"r");
        fs::create_dir(dir.path().join("empty")).unwrap();
        dir
    }

    #[test]
    fn search_workspace_scores_prefix_then_substring_then_subsequence() {
        let dir = search_tree();
        let page = search_workspace(
            dir.path(),
            "report",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
        )
        .unwrap();
        let order: Vec<&str> = page
            .entries
            .iter()
            .map(|entry| entry.relative_path.as_str())
            .collect();
        // Prefix matches first, then filename substring, then filename
        // subsequence; pruned trees never appear.
        assert_eq!(order[0], "report.txt");
        assert_eq!(order[1], "docs/my-report-final.txt");
        assert_eq!(order[2], "src/nested/r-eport.md");
        assert!(!order.iter().any(|path| path.contains("node_modules")));
        assert!(!order.iter().any(|path| path.starts_with("target/")));
        assert!(!order.iter().any(|path| path.starts_with(".git/")));
        assert!(!page.truncated);
        assert_eq!(page.canonical_root, fs::canonicalize(dir.path()).unwrap());
        let entry = page
            .entries
            .iter()
            .find(|entry| entry.relative_path == "report.txt")
            .unwrap();
        assert_eq!(entry.kind, RemoteEntryKindWire::File);
        assert_eq!(entry.name, "report.txt");
        assert_eq!(entry.size_bytes, 1);
        assert!(entry.full_path.ends_with("report.txt"));
    }

    #[test]
    fn search_workspace_handles_hidden_empty_query_and_directories() {
        let dir = search_tree();
        let hidden = search_workspace(
            dir.path(),
            "hidden",
            &SearchOptions {
                include_hidden: true,
                limit: 20,
            },
        )
        .unwrap();
        assert!(hidden
            .entries
            .iter()
            .any(|entry| entry.relative_path == ".hidden-report.txt"));
        let hidden_skipped = search_workspace(
            dir.path(),
            "hidden",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
        )
        .unwrap();
        assert!(hidden_skipped.entries.is_empty());

        let root_only = search_workspace(
            dir.path(),
            "",
            &SearchOptions {
                include_hidden: false,
                limit: 2,
            },
        )
        .unwrap();
        assert_eq!(root_only.entries.len(), 2);
        assert!(root_only.truncated);
        for entry in &root_only.entries {
            assert!(!entry.relative_path.contains('/'));
        }

        let directories = search_workspace(
            dir.path(),
            "src",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
        )
        .unwrap();
        assert_eq!(directories.entries[0].relative_path, "src");
        assert_eq!(directories.entries[0].kind, RemoteEntryKindWire::Directory);
        assert_eq!(directories.entries[0].size_bytes, 0);
    }

    #[cfg(unix)]
    #[test]
    fn search_workspace_never_follows_symlinked_directories() {
        let dir = tempdir();
        let outside = tempdir();
        write(&outside.path().join("outside-secret-report.txt"), b"x");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
        write(&dir.path().join("inside-report.txt"), b"x");
        let page = search_workspace(
            dir.path(),
            "report",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
        )
        .unwrap();
        let paths: Vec<&str> = page
            .entries
            .iter()
            .map(|entry| entry.relative_path.as_str())
            .collect();
        assert_eq!(paths, ["inside-report.txt"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn search_workspace_skips_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempdir();
        fs::write(dir.path().join(OsStr::from_bytes(b"bad-\xff-report")), b"x").unwrap();
        write(&dir.path().join("good-report.txt"), b"x");
        let page = search_workspace(
            dir.path(),
            "report",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
        )
        .unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].relative_path, "good-report.txt");
    }

    #[test]
    fn search_workspace_bounds_the_visit_budget_and_validates_input() {
        let dir = tempdir();
        for index in 0..6 {
            write(&dir.path().join(format!("match-{index}.txt")), b"x");
        }
        let capped = search_workspace_with_cap(
            dir.path(),
            "match",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
            3,
        )
        .unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.entries.len(), 3);

        let limited = search_workspace(
            dir.path(),
            "match",
            &SearchOptions {
                include_hidden: false,
                limit: 2,
            },
        )
        .unwrap();
        assert!(limited.truncated);
        assert_eq!(limited.entries.len(), 2);

        // Directories count as matches: an empty query returns root children
        // and does not recurse into them for the result page.
        let no_match = search_workspace(
            dir.path(),
            "zzz",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
        )
        .unwrap();
        assert!(no_match.entries.is_empty());
        assert!(!no_match.truncated);

        assert_eq!(
            search_workspace(
                dir.path(),
                "bad\u{0}query",
                &SearchOptions {
                    include_hidden: false,
                    limit: 20,
                }
            ),
            Err(RemoteFsError::InvalidArgument)
        );
        assert_eq!(
            search_workspace(
                &dir.path().join("missing"),
                "match",
                &SearchOptions {
                    include_hidden: false,
                    limit: 20,
                }
            ),
            Err(RemoteFsError::NotFound)
        );
        let file = dir.path().join("match-0.txt");
        assert_eq!(
            search_workspace(
                &file,
                "match",
                &SearchOptions {
                    include_hidden: false,
                    limit: 20,
                }
            ),
            Err(RemoteFsError::InvalidArgument)
        );
    }

    #[test]
    fn search_workspace_query_is_case_insensitive() {
        let dir = tempdir();
        write(&dir.path().join("Notes/REPORT.Q4.txt"), b"x");
        let page = search_workspace(
            dir.path(),
            "report",
            &SearchOptions {
                include_hidden: false,
                limit: 20,
            },
        )
        .unwrap();
        let paths: Vec<&str> = page
            .entries
            .iter()
            .map(|entry| entry.relative_path.as_str())
            .collect();
        assert_eq!(paths, ["Notes/REPORT.Q4.txt"]);
    }

    #[test]
    fn resolve_existing_path_classifies_and_maps_missing_paths() {
        let dir = tempdir();
        write(&dir.path().join("a.txt"), b"x");
        write(&dir.path().join("pic.png"), b"png");
        fs::create_dir(dir.path().join("folder")).unwrap();
        let file = resolve_existing_path(&dir.path().join("a.txt")).unwrap();
        assert_eq!(file.kind, RemoteEntryKindWire::File);
        assert_eq!(
            file.path,
            fs::canonicalize(dir.path().join("a.txt")).unwrap()
        );
        let image = resolve_existing_path(&dir.path().join("pic.png")).unwrap();
        assert_eq!(image.kind, RemoteEntryKindWire::Image);
        let directory = resolve_existing_path(&dir.path().join("folder")).unwrap();
        assert_eq!(directory.kind, RemoteEntryKindWire::Directory);
        assert_eq!(
            resolve_existing_path(&dir.path().join("missing")),
            Err(RemoteFsError::NotFound)
        );
        assert_eq!(
            resolve_existing_path(&PathBuf::from("/tmp/bad\0path")),
            Err(RemoteFsError::InvalidArgument)
        );
    }

    #[test]
    fn subsequence_matching_stays_bounded() {
        assert!(is_subsequence("report", "rpt"));
        assert!(is_subsequence("repair.rs", "rep"));
        assert!(!is_subsequence("report", "rpx"));
        assert!(!is_subsequence("abc", "abcd"));
        assert!(is_subsequence("anything", ""));
    }
}
