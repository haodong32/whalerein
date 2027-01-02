//! Remote Host filesystem browser: one store, generation-fenced loads.
//!
//! The store owns no I/O. The controller performs the capability probe and the
//! directory/search/mkdir calls, then applies a token-fenced result here.

use std::collections::HashMap;

use crate::app_state::backend::{DirectoryPage, RemoteDirEntry, WorkspaceSearchPage};
use crate::app_state::error::{AppError, ErrorCode};
use crate::app_state::snapshot::{
    breadcrumbs_for, path_is_under, remote_path_display_name, AppDraftRemoteRef,
    AppRemoteBrowserAnchor, AppRemoteBrowserEntry, AppRemoteBrowserFilter,
    AppRemoteBrowserLoadState, AppRemoteBrowserMode, AppRemoteEntryKind, RemoteBrowserSnapshot,
    SessionRef,
};
use crate::app_state::stores::op_fence::{OpFence, OpToken};

/// Upper bound on remembered recently visited directories.
const MAX_RECENT_PATHS: usize = 8;
/// Upper bound on cross-directory selected entries.
const MAX_SELECTED_PATHS: usize = 200;

#[derive(Default)]
pub(crate) struct RemoteBrowserStore {
    revision: u64,
    open: bool,
    host_id: String,
    host_name: String,
    mode: AppRemoteBrowserMode,
    /// Conversation the open multi-select page belongs to, when the controller
    /// opened it for one. `None` for single-directory pages and for seeded
    /// fixtures that project a page directly.
    target_session: Option<SessionRef>,
    anchor: AppRemoteBrowserAnchor,
    current_path: String,
    home_path: Option<String>,
    workspace_path: Option<String>,
    recent_paths: Vec<String>,
    recent_paths_by_host: HashMap<String, Vec<String>>,
    viewing_recent: bool,
    load_state: AppRemoteBrowserLoadState,
    /// Every entry the Host returned, before the local filter is applied.
    entries: Vec<AppRemoteBrowserEntry>,
    selected: Vec<(String, AppRemoteEntryKind)>,
    search_query: String,
    filter: AppRemoteBrowserFilter,
    can_create_folder: bool,
    can_browse: bool,
    next_cursor: Option<String>,
    loading_more: bool,
    refreshing: bool,
    load_more_error: Option<ErrorCode>,
    fence: OpFence,
}

impl RemoteBrowserStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    fn bump(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn host_id(&self) -> &str {
        &self.host_id
    }

    pub(crate) fn can_browse(&self) -> bool {
        self.open && self.can_browse
    }

    pub(crate) fn current_path(&self) -> &str {
        &self.current_path
    }

    pub(crate) fn workspace_path(&self) -> Option<&str> {
        self.workspace_path.as_deref()
    }

    pub(crate) fn search_query(&self) -> &str {
        &self.search_query
    }

    pub(crate) fn anchor(&self) -> AppRemoteBrowserAnchor {
        self.anchor
    }

    pub(crate) fn target_session(&self) -> Option<&SessionRef> {
        self.target_session.as_ref()
    }

    pub(crate) fn set_target_session(&mut self, target: Option<SessionRef>) {
        self.target_session = target;
    }

    pub(crate) fn is_viewing_recent(&self) -> bool {
        self.viewing_recent
    }

    pub(crate) fn snapshot(&self) -> RemoteBrowserSnapshot {
        let entries = if self.viewing_recent {
            let query = self.search_query.trim().to_ascii_lowercase();
            self.recent_paths
                .iter()
                .filter(|path| {
                    if query.is_empty() {
                        return true;
                    }
                    let name = remote_path_display_name(path).to_ascii_lowercase();
                    name.contains(&query) || path.to_ascii_lowercase().contains(&query)
                })
                .map(|path| AppRemoteBrowserEntry {
                    name: remote_path_display_name(path),
                    full_path: path.clone(),
                    relative_path: path.clone(),
                    kind: AppRemoteEntryKind::Directory,
                    is_hidden: false,
                    size_bytes: 0,
                })
                .collect()
        } else {
            self.entries
                .iter()
                .filter(|entry| {
                    if self.mode == AppRemoteBrowserMode::SingleDirectory
                        && !self.search_query.trim().is_empty()
                        && entry.kind != AppRemoteEntryKind::Directory
                    {
                        return false;
                    }
                    match self.filter {
                        AppRemoteBrowserFilter::All => true,
                        AppRemoteBrowserFilter::Images => entry.kind == AppRemoteEntryKind::Image,
                        AppRemoteBrowserFilter::Directories => {
                            entry.kind == AppRemoteEntryKind::Directory
                        }
                    }
                })
                .cloned()
                .collect()
        };
        RemoteBrowserSnapshot {
            revision: self.revision,
            host_id: self.host_id.clone(),
            host_name: self.host_name.clone(),
            mode: self.mode,
            anchor: self.anchor,
            current_path: self.current_path.clone(),
            home_path: self.home_path.clone(),
            workspace_path: self.workspace_path.clone(),
            breadcrumbs: breadcrumbs_for(&self.current_path),
            recent_paths: self.recent_paths.clone(),
            load_state: self.load_state.clone(),
            entries,
            selected_paths: self.selected_paths(),
            search_query: self.search_query.clone(),
            filter: self.filter,
            can_create_folder: self.can_create_folder,
            has_more: !self.viewing_recent
                && self.next_cursor.is_some()
                && self.search_query.is_empty(),
            loading_more: self.loading_more,
            refreshing: self.refreshing,
            load_more_error: self.load_more_error,
        }
    }

    fn selected_paths(&self) -> Vec<String> {
        let mut paths: Vec<String> = self.selected.iter().map(|(path, _)| path.clone()).collect();
        paths.sort();
        paths
    }

    /// Open the browser for one Host.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        &mut self,
        host_id: &str,
        host_name: &str,
        mode: AppRemoteBrowserMode,
        workspace_path: Option<String>,
        initial_path: Option<String>,
        initial_selected_paths: Vec<String>,
        seeded_recent_paths: Vec<String>,
        can_browse: bool,
        can_create_folder: bool,
    ) {
        self.open = true;
        self.host_id = host_id.to_owned();
        self.host_name = host_name.to_owned();
        self.mode = mode;
        self.target_session = None;
        self.workspace_path = workspace_path;
        self.home_path = None;
        self.current_path = initial_path.unwrap_or_default();
        self.anchor = AppRemoteBrowserAnchor::Workspace;
        self.viewing_recent = false;
        let mut remembered = self
            .recent_paths_by_host
            .get(host_id)
            .cloned()
            .unwrap_or_default();
        for path in seeded_recent_paths {
            if !path.is_empty() && !remembered.contains(&path) {
                remembered.push(path);
            }
        }
        remembered.truncate(MAX_RECENT_PATHS);
        self.recent_paths = remembered.clone();
        if !remembered.is_empty() {
            self.recent_paths_by_host
                .insert(host_id.to_owned(), remembered);
        }
        self.load_state = AppRemoteBrowserLoadState::Idle;
        self.entries.clear();
        self.selected.clear();
        for path in initial_selected_paths {
            if !path.is_empty() && !self.selected.iter().any(|(known, _)| known == &path) {
                self.selected.push((path, AppRemoteEntryKind::File));
            }
        }
        self.selected.truncate(MAX_SELECTED_PATHS);
        self.search_query.clear();
        self.filter = AppRemoteBrowserFilter::All;
        self.can_browse = can_browse;
        self.can_create_folder = can_create_folder;
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.fence.invalidate();
        self.bump();
    }

    /// Close the browser page while keeping the chosen value readable.
    ///
    /// The picker is a modal flow: after `RemoteBrowserApplySelection` the
    /// shell needs the chosen directory (single-directory mode) or the applied
    /// reference set synchronously, so closing only drops the page state
    /// (entries, search, load state, capability flags) and preserves
    /// `current_path` and `selected_paths`. `OpenRemoteBrowser` and an identity
    /// reset are the transitions that reset them.
    pub(crate) fn close(&mut self) {
        if !self.open {
            return;
        }
        self.open = false;
        self.entries.clear();
        self.load_state = AppRemoteBrowserLoadState::Idle;
        self.search_query.clear();
        self.filter = AppRemoteBrowserFilter::default();
        self.can_create_folder = false;
        self.can_browse = false;
        self.home_path = None;
        self.workspace_path = None;
        self.viewing_recent = false;
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.fence.invalidate();
        self.bump();
    }

    /// Drop every identity-scoped projection, including the remembered pick.
    pub(crate) fn reset_identity(&mut self) {
        if !self.open
            && self.host_id.is_empty()
            && self.selected.is_empty()
            && self.current_path.is_empty()
            && self.target_session.is_none()
            && self.recent_paths_by_host.is_empty()
        {
            self.fence.invalidate();
            return;
        }
        self.recent_paths_by_host.clear();
        self.clear_all();
    }

    /// Drop the projection when its Host was removed by an account change.
    pub(crate) fn clear_hosts(&mut self, removed_hosts: &[String]) {
        for host in removed_hosts {
            self.recent_paths_by_host.remove(host);
        }
        if !self.host_id.is_empty() && removed_hosts.iter().any(|host| host == &self.host_id) {
            self.clear_all();
        }
    }

    fn clear_all(&mut self) {
        self.open = false;
        self.host_id.clear();
        self.host_name.clear();
        self.mode = AppRemoteBrowserMode::default();
        self.target_session = None;
        self.anchor = AppRemoteBrowserAnchor::default();
        self.current_path.clear();
        self.home_path = None;
        self.workspace_path = None;
        self.recent_paths.clear();
        self.viewing_recent = false;
        self.load_state = AppRemoteBrowserLoadState::Idle;
        self.entries.clear();
        self.selected.clear();
        self.search_query.clear();
        self.filter = AppRemoteBrowserFilter::default();
        self.can_create_folder = false;
        self.can_browse = false;
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.fence.invalidate();
        self.bump();
    }

    /// Begin one directory read. Returns `None` when the browser is closed.
    pub(crate) fn begin_load(&mut self) -> Option<OpToken> {
        if !self.open {
            return None;
        }
        if !self.can_browse {
            self.project_unavailable(AppRemoteBrowserLoadState::Failed {
                message: ErrorCode::Unsupported.as_str().to_owned(),
            });
            return None;
        }
        let token = self.fence.begin();
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.load_state = AppRemoteBrowserLoadState::Loading;
        self.bump();
        Some(token)
    }

    /// Begin an in-place refresh over an already loaded listing so the UI keeps
    /// the scroll view mounted instead of flashing a full-screen spinner.
    /// Falls back to `begin_load` when no listing is currently loaded.
    pub(crate) fn begin_refresh(&mut self) -> Option<OpToken> {
        if !self.open {
            return None;
        }
        if !self.can_browse {
            self.project_unavailable(AppRemoteBrowserLoadState::Failed {
                message: ErrorCode::Unsupported.as_str().to_owned(),
            });
            return None;
        }
        if !matches!(self.load_state, AppRemoteBrowserLoadState::Loaded { .. }) {
            return self.begin_load();
        }
        let token = self.fence.begin();
        self.refreshing = true;
        self.loading_more = false;
        self.load_more_error = None;
        self.bump();
        Some(token)
    }

    /// Update capability flags on refresh (e.g. when a Host comes back online).
    pub(crate) fn update_capabilities(&mut self, can_browse: bool, can_create_folder: bool) {
        if !self.open {
            return;
        }
        self.can_browse = can_browse;
        self.can_create_folder = can_create_folder;
    }

    /// Apply one fenced directory response.
    pub(crate) fn apply_directory(&mut self, token: OpToken, page: &DirectoryPage) -> bool {
        if !self.open || !self.fence.accepts(token) {
            return false;
        }
        self.current_path = page.canonical_path.clone();
        if !page.home_path.is_empty() {
            self.home_path = Some(page.home_path.clone());
        }
        self.entries = page.entries.iter().map(project_entry).collect();
        self.next_cursor = page.next_cursor.clone();
        // Directory responses never rewrite the search field: a query typed
        // while this read was in flight is newer than the response. Explicit
        // transitions own the clear (`set_search_query("")` for CreateFolder,
        // `navigate`/`select_anchor`/`open`/`close` for page changes).
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.viewing_recent = false;
        self.load_state = AppRemoteBrowserLoadState::Loaded {
            truncated_total: page.truncated.then_some(page.total_count),
        };
        self.remember_recent(&page.canonical_path);
        self.anchor = self.derive_anchor();
        self.bump();
        true
    }

    /// Begin loading the next directory page. Returns `None` when no cursor is
    /// available, a search is active, or another page load is already in flight.
    pub(crate) fn begin_load_more(&mut self) -> Option<(OpToken, String)> {
        if !self.open
            || !self.can_browse
            || self.viewing_recent
            || self.loading_more
            || !self.search_query.is_empty()
        {
            return None;
        }
        let cursor = self.next_cursor.clone()?;
        let token = self.fence.begin();
        self.loading_more = true;
        self.load_more_error = None;
        self.bump();
        Some((token, cursor))
    }

    /// Append one fenced continuation page to the current directory entries.
    pub(crate) fn apply_directory_page(&mut self, token: OpToken, page: &DirectoryPage) -> bool {
        if !self.open || !self.fence.accepts(token) {
            return false;
        }
        for entry in page.entries.iter().map(project_entry) {
            if !self
                .entries
                .iter()
                .any(|existing| existing.full_path == entry.full_path)
            {
                self.entries.push(entry);
            }
        }
        self.next_cursor = page.next_cursor.clone();
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.load_state = AppRemoteBrowserLoadState::Loaded {
            truncated_total: page.truncated.then_some(page.total_count),
        };
        self.bump();
        true
    }

    /// Clear `loading_more` and record the failure code when a continuation
    /// read fails without dropping the already-loaded entries.
    pub(crate) fn fail_load_more(&mut self, token: OpToken, error: &AppError) -> bool {
        if !self.open || !self.fence.accepts(token) {
            return false;
        }
        self.loading_more = false;
        self.load_more_error = Some(error.code);
        self.bump();
        true
    }

    /// Begin one workspace/directory search. Keeps the existing listing mounted
    /// via `refreshing` when a listing is already loaded so typing does not
    /// flash a full-screen spinner on every keystroke.
    pub(crate) fn begin_search(&mut self) -> Option<OpToken> {
        if !self.open {
            return None;
        }
        if !self.can_browse {
            self.project_unavailable(AppRemoteBrowserLoadState::Failed {
                message: ErrorCode::Unsupported.as_str().to_owned(),
            });
            return None;
        }
        let token = self.fence.begin();
        self.next_cursor = None;
        self.loading_more = false;
        self.load_more_error = None;
        if matches!(self.load_state, AppRemoteBrowserLoadState::Loaded { .. }) {
            self.refreshing = true;
        } else {
            self.refreshing = false;
            self.load_state = AppRemoteBrowserLoadState::Loading;
        }
        self.bump();
        Some(token)
    }

    /// Apply one fenced search response without overwriting `current_path`, so
    /// clearing the search query returns to the directory the user was browsing.
    pub(crate) fn apply_search(&mut self, token: OpToken, page: &WorkspaceSearchPage) -> bool {
        if !self.open || !self.fence.accepts(token) {
            return false;
        }
        if self.current_path.is_empty() && !page.canonical_root.is_empty() {
            self.current_path = page.canonical_root.clone();
        }
        self.entries = page.entries.iter().map(project_entry).collect();
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.load_state = AppRemoteBrowserLoadState::Loaded {
            truncated_total: None,
        };
        self.anchor = self.derive_anchor();
        self.bump();
        true
    }

    /// Apply one fenced failure. Later results from the same fence are dropped.
    pub(crate) fn fail(&mut self, token: OpToken, error: &AppError) -> bool {
        if !self.open || !self.fence.accepts(token) {
            return false;
        }
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.load_state = load_state_for_error(error);
        self.entries.clear();
        self.bump();
        true
    }

    /// Project one unavailable load state without a network result.
    ///
    /// Used for the local preflight outcomes (confirmed offline Host, a Host
    /// that does not advertise remote browsing) and for a Host-backed
    /// transition that cannot start a read. Clears any mounted listing and
    /// invalidates the in-flight fence, so `.loaded` stays reserved for
    /// directories the Host actually returned and a late response cannot
    /// restore a listing the user already left.
    pub(crate) fn project_unavailable(&mut self, load_state: AppRemoteBrowserLoadState) -> bool {
        if !self.open {
            return false;
        }
        let had_entries = !self.entries.is_empty();
        let state_changed = self.load_state != load_state;
        self.entries.clear();
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.fence.invalidate();
        self.load_state = load_state;
        if state_changed || had_entries {
            self.bump();
            true
        } else {
            false
        }
    }

    /// Point the browser at one directory and drop the previous listing.
    ///
    /// Returns `false` when the browser is closed; the caller decides whether a
    /// load is needed.
    pub(crate) fn navigate(&mut self, path: &str) -> bool {
        if !self.open {
            return false;
        }
        self.viewing_recent = false;
        self.current_path = path.to_owned();
        self.search_query.clear();
        self.entries.clear();
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.fence.invalidate();
        self.anchor = self.derive_anchor();
        self.bump();
        true
    }

    /// Resolve the target path for one anchor.
    ///
    /// Returns `Some(target)` when the controller should load a Host directory
    /// (`""` = Host `$HOME`), or `None` when switching to the local `Recent`
    /// directory list (which needs no Host round trip).
    pub(crate) fn select_anchor(&mut self, anchor: AppRemoteBrowserAnchor) -> Option<String> {
        if !self.open {
            return None;
        }
        if anchor == AppRemoteBrowserAnchor::Recent {
            self.anchor = AppRemoteBrowserAnchor::Recent;
            self.viewing_recent = true;
            self.search_query.clear();
            self.next_cursor = None;
            self.loading_more = false;
            self.refreshing = false;
            self.load_more_error = None;
            self.load_state = AppRemoteBrowserLoadState::Loaded {
                truncated_total: None,
            };
            self.fence.invalidate();
            self.bump();
            return None;
        }
        let target = match anchor {
            AppRemoteBrowserAnchor::Workspace => self.workspace_path.clone().unwrap_or_default(),
            AppRemoteBrowserAnchor::Home => self.home_path.clone().unwrap_or_default(),
            AppRemoteBrowserAnchor::Recent => unreachable!(),
        };
        self.viewing_recent = false;
        self.anchor = anchor;
        self.search_query.clear();
        self.entries.clear();
        self.next_cursor = None;
        self.loading_more = false;
        self.refreshing = false;
        self.load_more_error = None;
        self.fence.invalidate();
        self.current_path = target.clone();
        self.bump();
        Some(target)
    }

    /// Record the search query; an empty query restores the directory view.
    pub(crate) fn set_search_query(&mut self, query: &str) -> bool {
        if !self.open {
            return false;
        }
        if self.search_query == query {
            return false;
        }
        self.search_query = query.to_owned();
        self.fence.invalidate();
        self.bump();
        true
    }

    /// Change the local entry filter. Needs no round trip.
    pub(crate) fn set_filter(&mut self, filter: AppRemoteBrowserFilter) -> bool {
        if !self.open || self.filter == filter {
            return false;
        }
        self.filter = filter;
        self.bump();
        true
    }

    /// Toggle one path in the cross-directory selection.
    pub(crate) fn toggle_select(&mut self, path: &str) -> bool {
        if !self.open || path.is_empty() {
            return false;
        }
        if let Some(index) = self.selected.iter().position(|(known, _)| known == path) {
            self.selected.remove(index);
        } else {
            if self.selected.len() >= MAX_SELECTED_PATHS {
                return false;
            }
            let kind = self
                .entries
                .iter()
                .find(|entry| entry.full_path == path)
                .map(|entry| entry.kind)
                .unwrap_or(AppRemoteEntryKind::File);
            self.selected.push((path.to_owned(), kind));
        }
        self.bump();
        true
    }

    pub(crate) fn clear_selection(&mut self) -> bool {
        if !self.open || self.selected.is_empty() {
            return false;
        }
        self.selected.clear();
        self.bump();
        true
    }

    /// Project the current selection as draft remote references.
    ///
    /// The returned refs are deduplicated by full path.
    pub(crate) fn selection_refs(&self) -> Vec<AppDraftRemoteRef> {
        if !self.open {
            return Vec::new();
        }
        let mut refs: Vec<AppDraftRemoteRef> = Vec::new();
        for (full_path, kind) in self.selected.clone() {
            if refs.iter().any(|existing| existing.full_path == full_path) {
                continue;
            }
            let display_path = self.display_path(&full_path);
            refs.push(AppDraftRemoteRef {
                id: format!("remote-ref-{}", refs.len() + 1),
                host_name: self.host_name.clone(),
                display_path,
                full_path,
                kind,
            });
        }
        refs
    }

    /// Apply the picker value and close the page.
    ///
    /// Single-directory mode replaces the selection with the current directory
    /// so `RemoteBrowserSnapshot.selected_paths[0]` is the chosen working
    /// directory; multi-select mode projects the existing selection into draft
    /// remote references. Either way the projection stays readable after the
    /// page closes until the next open or an identity reset.
    ///
    /// Returns `None` when the page is not open: a closed page has no pending
    /// pick to apply. `Some(Vec::new())` is reserved for an open page whose
    /// selection is empty (the caller-confirmed "uncheck all" apply), so a
    /// stale or duplicate apply after close can never be mistaken for an
    /// authoritative empty selection.
    pub(crate) fn apply_selection(&mut self) -> Option<Vec<AppDraftRemoteRef>> {
        if !self.open {
            return None;
        }
        if self.mode == AppRemoteBrowserMode::SingleDirectory && !self.current_path.is_empty() {
            self.selected = vec![(self.current_path.clone(), AppRemoteEntryKind::Directory)];
        }
        let refs = self.selection_refs();
        self.close();
        Some(refs)
    }

    fn display_path(&self, full_path: &str) -> String {
        let Some(workspace) = &self.workspace_path else {
            return full_path.to_owned();
        };
        if !path_is_under(workspace, full_path) {
            return full_path.to_owned();
        }
        let workspace = workspace.trim_end_matches(['/', '\\']);
        full_path
            .strip_prefix(workspace)
            .map(|rest| rest.trim_start_matches(['/', '\\']).to_owned())
            .filter(|rest| !rest.is_empty())
            .unwrap_or_else(|| full_path.to_owned())
    }

    fn remember_recent(&mut self, path: &str) {
        if path.is_empty() {
            return;
        }
        self.recent_paths.retain(|recent| recent != path);
        self.recent_paths.insert(0, path.to_owned());
        self.recent_paths.truncate(MAX_RECENT_PATHS);
        if !self.host_id.is_empty() {
            self.recent_paths_by_host
                .insert(self.host_id.clone(), self.recent_paths.clone());
        }
    }

    fn derive_anchor(&self) -> AppRemoteBrowserAnchor {
        if self.viewing_recent {
            return AppRemoteBrowserAnchor::Recent;
        }
        // Check workspace before home: workspaces almost always live inside
        // `$HOME`, so checking home first would flip every workspace listing
        // back to `Home`.
        if let Some(workspace) = &self.workspace_path {
            if path_is_under(workspace, &self.current_path) {
                return AppRemoteBrowserAnchor::Workspace;
            }
        }
        if let Some(home) = &self.home_path {
            if path_is_under(home, &self.current_path) {
                return AppRemoteBrowserAnchor::Home;
            }
        }
        self.anchor
    }
}

fn project_entry(entry: &RemoteDirEntry) -> AppRemoteBrowserEntry {
    AppRemoteBrowserEntry {
        name: entry.name.clone(),
        full_path: entry.full_path.clone(),
        relative_path: entry.relative_path.clone(),
        kind: match entry.kind {
            crate::api::RemoteEntryKind::Directory => AppRemoteEntryKind::Directory,
            crate::api::RemoteEntryKind::Image => AppRemoteEntryKind::Image,
            crate::api::RemoteEntryKind::File => AppRemoteEntryKind::File,
        },
        is_hidden: entry.is_hidden,
        size_bytes: entry.size_bytes,
    }
}

pub(crate) fn load_state_for_error(error: &AppError) -> AppRemoteBrowserLoadState {
    match error.code {
        ErrorCode::HostOffline | ErrorCode::Unavailable => AppRemoteBrowserLoadState::Offline {
            message: error.code.as_str().to_owned(),
        },
        ErrorCode::Unauthorized | ErrorCode::Revoked => {
            AppRemoteBrowserLoadState::PermissionDenied {
                message: error.code.as_str().to_owned(),
            }
        }
        code => AppRemoteBrowserLoadState::Failed {
            message: code.as_str().to_owned(),
        },
    }
}

/// Deterministic seeding entry point for scenario/preview fixtures.
///
/// Only `#[cfg]`-free code may call this; it bypasses the network fence because
/// a fixture has no Host to ask and already carries the post-load projection.
impl RemoteBrowserStore {
    pub(crate) fn seed(&mut self, snapshot: &RemoteBrowserSnapshot) {
        self.open(
            &snapshot.host_id,
            &snapshot.host_name,
            snapshot.mode,
            snapshot.workspace_path.clone(),
            Some(snapshot.current_path.clone()),
            Vec::new(),
            snapshot.recent_paths.clone(),
            true,
            snapshot.can_create_folder,
        );
        self.entries = snapshot.entries.clone();
        self.home_path = snapshot.home_path.clone();
        self.recent_paths = snapshot.recent_paths.clone();
        self.search_query = snapshot.search_query.clone();
        self.filter = snapshot.filter;
        self.load_state = snapshot.load_state.clone();
        self.selected = snapshot
            .selected_paths
            .iter()
            .map(|path| {
                let kind = self
                    .entries
                    .iter()
                    .find(|entry| &entry.full_path == path)
                    .map(|entry| entry.kind)
                    .unwrap_or(AppRemoteEntryKind::File);
                (path.clone(), kind)
            })
            .collect();
        self.anchor = snapshot.anchor;
        self.bump();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, kind: AppRemoteEntryKind, hidden: bool) -> RemoteDirEntry {
        RemoteDirEntry {
            name: name.to_owned(),
            full_path: format!("/work/{name}"),
            relative_path: name.to_owned(),
            kind: match kind {
                AppRemoteEntryKind::Directory => crate::api::RemoteEntryKind::Directory,
                AppRemoteEntryKind::Image => crate::api::RemoteEntryKind::Image,
                AppRemoteEntryKind::File => crate::api::RemoteEntryKind::File,
            },
            is_hidden: hidden,
            size_bytes: 1,
        }
    }

    fn page(entries: Vec<RemoteDirEntry>, truncated: bool) -> DirectoryPage {
        DirectoryPage {
            canonical_path: "/work".to_owned(),
            home_path: "/Users/me".to_owned(),
            parent_path: Some("/".to_owned()),
            entries,
            total_count: 7,
            truncated,
            next_cursor: truncated.then(|| "offset:2".to_owned()),
        }
    }

    #[test]
    fn load_more_appends_deduped_entries_and_preserves_list_on_failure() {
        let mut store = open_store();
        let token = store.begin_load().expect("load");
        assert!(store.apply_directory(
            token,
            &page(
                vec![
                    entry("a.rs", AppRemoteEntryKind::File, false),
                    entry("b.rs", AppRemoteEntryKind::File, false),
                ],
                true,
            ),
        ));
        assert!(store.snapshot().has_more);
        assert!(!store.snapshot().loading_more);

        // Failed continuation clears loading_more without dropping page 1.
        let (fail_token, cursor) = store.begin_load_more().expect("first load more");
        assert_eq!(cursor, "offset:2");
        assert!(store.snapshot().loading_more);
        assert!(store.begin_load_more().is_none(), "single in-flight page");
        assert!(store.fail_load_more(fail_token, &AppError::new(ErrorCode::Timeout)));
        assert!(!store.snapshot().loading_more);
        assert_eq!(store.snapshot().load_more_error, Some(ErrorCode::Timeout));
        assert!(store.snapshot().has_more);
        assert_eq!(store.snapshot().entries.len(), 2);

        // Successful continuation appends only unseen entries and clears cursor.
        let (next_token, _) = store.begin_load_more().expect("retry load more");
        assert!(store.apply_directory_page(
            next_token,
            &page(
                vec![
                    entry("b.rs", AppRemoteEntryKind::File, false),
                    entry("c.rs", AppRemoteEntryKind::File, false),
                ],
                false,
            ),
        ));
        let snapshot = store.snapshot();
        assert!(!snapshot.has_more);
        assert!(!snapshot.loading_more);
        let names: Vec<_> = snapshot.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a.rs", "b.rs", "c.rs"]);
    }

    fn open_store() -> RemoteBrowserStore {
        let mut store = RemoteBrowserStore::default();
        store.open(
            "host",
            "Host",
            AppRemoteBrowserMode::MultiSelectReference,
            Some("/work".to_owned()),
            None,
            Vec::new(),
            Vec::new(),
            true,
            true,
        );
        store
    }

    #[test]
    fn opening_projects_an_anchored_loading_state() {
        let store = open_store();
        let snapshot = store.snapshot();
        assert_eq!(snapshot.host_id, "host");
        assert_eq!(snapshot.host_name, "Host");
        assert_eq!(snapshot.anchor, AppRemoteBrowserAnchor::Workspace);
        assert_eq!(snapshot.current_path, "");
        assert!(snapshot.can_create_folder);
        assert_eq!(store.revision(), 1);
    }

    #[test]
    fn a_fenced_directory_result_projects_entries_breadcrumbs_and_anchor() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        assert_eq!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Loading
        );
        assert!(store.apply_directory(
            token,
            &page(
                vec![
                    entry("docs", AppRemoteEntryKind::Directory, false),
                    entry("notes.md", AppRemoteEntryKind::File, false),
                    entry(".env", AppRemoteEntryKind::File, true),
                ],
                false,
            )
        ));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.current_path, "/work");
        assert_eq!(snapshot.home_path.as_deref(), Some("/Users/me"));
        assert_eq!(snapshot.entries.len(), 3, "hidden entries stay projected");
        assert!(snapshot.entries[2].is_hidden);
        assert_eq!(
            snapshot
                .breadcrumbs
                .last()
                .map(|crumb| crumb.full_path.as_str()),
            Some("/work")
        );
        assert_eq!(snapshot.anchor, AppRemoteBrowserAnchor::Workspace);
        assert_eq!(
            snapshot.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert_eq!(snapshot.recent_paths, vec!["/work".to_owned()]);
    }

    #[test]
    fn a_truncated_page_reports_the_full_total() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &page(vec![entry("a", AppRemoteEntryKind::File, false)], true),
        );
        assert_eq!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: Some(7)
            }
        );
    }

    #[test]
    fn stale_tokens_are_dropped() {
        let mut store = open_store();
        let first = store.begin_load().expect("first");
        let second = store.begin_load().expect("second");
        assert!(!store.apply_directory(
            first,
            &page(vec![entry("late", AppRemoteEntryKind::File, false)], false)
        ));
        assert!(store.apply_directory(
            second,
            &page(
                vec![entry("current", AppRemoteEntryKind::File, false)],
                false
            )
        ));
        assert_eq!(store.snapshot().entries.len(), 1);
        assert_eq!(store.snapshot().entries[0].name, "current");
    }

    #[test]
    fn filters_are_applied_locally_without_a_reload() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &page(
                vec![
                    entry("docs", AppRemoteEntryKind::Directory, false),
                    entry("chart.png", AppRemoteEntryKind::Image, false),
                    entry("notes.md", AppRemoteEntryKind::File, false),
                ],
                false,
            ),
        );
        let revision = store.revision();
        assert!(store.set_filter(AppRemoteBrowserFilter::Images));
        assert!(store.revision() > revision);
        assert_eq!(store.snapshot().entries.len(), 1);
        assert_eq!(store.snapshot().entries[0].name, "chart.png");
        assert!(!store.set_filter(AppRemoteBrowserFilter::Images));
        store.set_filter(AppRemoteBrowserFilter::Directories);
        assert_eq!(store.snapshot().entries[0].name, "docs");
        store.set_filter(AppRemoteBrowserFilter::All);
        assert_eq!(store.snapshot().entries.len(), 3);
    }

    #[test]
    fn offline_and_permission_failures_project_typed_states() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        assert!(store.fail(token, &AppError::new(ErrorCode::HostOffline)));
        assert_eq!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Offline {
                message: "host_offline".to_owned()
            }
        );
        let token = store.begin_load().expect("token");
        assert!(store.fail(token, &AppError::new(ErrorCode::Unauthorized)));
        assert_eq!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::PermissionDenied {
                message: "unauthorized".to_owned()
            }
        );
        let token = store.begin_load().expect("token");
        assert!(store.fail(token, &AppError::new(ErrorCode::NotFound)));
        assert_eq!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Failed {
                message: "not_found".to_owned()
            }
        );
        let stale = store.begin_load().expect("token");
        let replacement = store.begin_load().expect("replacement");
        assert!(!store.fail(stale, &AppError::new(ErrorCode::Timeout)));
        assert_eq!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Loading
        );
        assert!(store.apply_directory(replacement, &page(Vec::new(), false)));
    }

    #[test]
    fn navigation_and_anchor_switching_drop_the_previous_listing() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &page(vec![entry("a", AppRemoteEntryKind::File, false)], false),
        );
        assert!(store.navigate("/work/sub"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.current_path, "/work/sub");
        assert!(snapshot.entries.is_empty());

        let target = store
            .select_anchor(AppRemoteBrowserAnchor::Home)
            .expect("home target");
        assert_eq!(target, "/Users/me");
        assert_eq!(store.snapshot().anchor, AppRemoteBrowserAnchor::Home);

        let target = store
            .select_anchor(AppRemoteBrowserAnchor::Workspace)
            .expect("workspace target");
        assert_eq!(target, "/work");

        let mut store = RemoteBrowserStore::default();
        store.open(
            "host",
            "Host",
            AppRemoteBrowserMode::MultiSelectReference,
            None,
            None,
            Vec::new(),
            vec!["/Users/me/proj-a".to_owned(), "/Users/me/proj-b".to_owned()],
            true,
            false,
        );
        assert_eq!(
            store.select_anchor(AppRemoteBrowserAnchor::Recent),
            None,
            "Recent projects remembered directories locally without a Host round trip"
        );
        assert_eq!(store.snapshot().anchor, AppRemoteBrowserAnchor::Recent);
        assert_eq!(store.snapshot().entries.len(), 2);
        assert!(store.set_search_query("proj-b"));
        assert_eq!(store.snapshot().entries.len(), 1);
        assert_eq!(store.snapshot().entries[0].full_path, "/Users/me/proj-b");
    }

    #[test]
    fn selection_is_sorted_deduplicated_and_projected_as_draft_refs() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &page(
                vec![
                    entry("a", AppRemoteEntryKind::File, false),
                    entry("b", AppRemoteEntryKind::Directory, false),
                ],
                false,
            ),
        );
        assert!(store.toggle_select("/work/b"));
        assert!(store.toggle_select("/work/a"));
        assert!(store.toggle_select("/work/b"), "second toggle deselects");
        assert_eq!(store.snapshot().selected_paths, vec!["/work/a".to_owned()]);
        let refs = store.selection_refs();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].full_path, "/work/a");
        assert_eq!(refs[0].display_path, "a");
        assert_eq!(refs[0].host_name, "Host");
        assert_eq!(refs[0].kind, AppRemoteEntryKind::File);

        assert!(store.clear_selection());
        assert!(!store.clear_selection());
        assert!(store.selection_refs().is_empty());
        assert!(!store.toggle_select(""));
    }

    #[test]
    fn single_directory_apply_projects_the_chosen_directory_and_keeps_it_readable() {
        let mut store = RemoteBrowserStore::default();
        store.open(
            "host",
            "Host",
            AppRemoteBrowserMode::SingleDirectory,
            Some("/work".to_owned()),
            None,
            Vec::new(),
            Vec::new(),
            true,
            false,
        );
        let token = store.begin_load().expect("token");
        store.apply_directory(token, &page(Vec::new(), false));
        let refs = store
            .apply_selection()
            .expect("an open page has a pick to apply");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].full_path, "/work");
        assert_eq!(refs[0].kind, AppRemoteEntryKind::Directory);
        assert_eq!(refs[0].display_path, "/work");
        // The page closed but the shell can still read the chosen cwd.
        assert!(!store.is_open());
        let snapshot = store.snapshot();
        assert_eq!(snapshot.selected_paths, vec!["/work".to_owned()]);
        assert_eq!(snapshot.current_path, "/work");
        assert_eq!(snapshot.load_state, AppRemoteBrowserLoadState::Idle);
        assert!(snapshot.entries.is_empty());

        // The next open is the transition that resets the remembered pick.
        store.open(
            "host",
            "Host",
            AppRemoteBrowserMode::SingleDirectory,
            Some("/work".to_owned()),
            None,
            Vec::new(),
            Vec::new(),
            true,
            false,
        );
        assert!(store.snapshot().selected_paths.is_empty());
        assert_eq!(
            store.apply_selection(),
            Some(Vec::new()),
            "an open page with nothing selected still applies an empty pick"
        );
        assert_eq!(store.apply_selection(), None);
    }

    #[test]
    fn multi_select_apply_projects_refs_and_preserves_the_selection() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &page(
                vec![
                    entry("a", AppRemoteEntryKind::File, false),
                    entry("b", AppRemoteEntryKind::Directory, false),
                ],
                false,
            ),
        );
        store.toggle_select("/work/b");
        store.toggle_select("/work/a");
        let refs = store
            .apply_selection()
            .expect("an open page has a pick to apply");
        assert_eq!(refs.len(), 2);
        assert!(!store.is_open());
        assert_eq!(
            store.snapshot().selected_paths,
            vec!["/work/a".to_owned(), "/work/b".to_owned()]
        );
        let closed = store.snapshot();
        assert_eq!(store.apply_selection(), None);
        assert_eq!(store.snapshot(), closed);
    }

    #[test]
    fn closed_page_apply_returns_none_distinct_from_an_open_empty_selection() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &page(vec![entry("a", AppRemoteEntryKind::File, false)], false),
        );
        assert!(store.toggle_select("/work/a"));
        store.close();
        let closed = store.snapshot();
        assert_eq!(closed.selected_paths, vec!["/work/a".to_owned()]);
        assert_eq!(
            store.apply_selection(),
            None,
            "a closed page has no pending pick to apply"
        );
        assert!(!store.is_open());
        assert_eq!(
            store.snapshot(),
            closed,
            "a closed-page apply must not mutate the projection"
        );

        // An open multi-select page with nothing selected still applies: that
        // empty set is the authoritative "uncheck all" confirmation.
        store.open(
            "host",
            "Host",
            AppRemoteBrowserMode::MultiSelectReference,
            Some("/work".to_owned()),
            None,
            Vec::new(),
            Vec::new(),
            true,
            true,
        );
        let token = store.begin_load().expect("token");
        store.apply_directory(token, &page(Vec::new(), false));
        assert_eq!(store.apply_selection(), Some(Vec::new()));
        assert!(!store.is_open());
        assert!(store.snapshot().selected_paths.is_empty());
    }

    #[test]
    fn target_session_is_cleared_by_open_and_identity_reset() {
        let mut store = open_store();
        let target = SessionRef::new("host", "session-a");
        store.set_target_session(Some(target.clone()));
        assert_eq!(store.target_session(), Some(&target));
        store.close();
        assert_eq!(
            store.target_session(),
            Some(&target),
            "closing the page keeps the picker's target readable until the next open"
        );
        store.open(
            "host",
            "Host",
            AppRemoteBrowserMode::MultiSelectReference,
            Some("/work".to_owned()),
            None,
            Vec::new(),
            Vec::new(),
            true,
            true,
        );
        assert_eq!(
            store.target_session(),
            None,
            "a fresh open starts unbound until the controller records its conversation"
        );
        store.set_target_session(Some(target.clone()));
        store.reset_identity();
        assert_eq!(store.target_session(), None);
        assert!(!store.is_open());
    }

    #[test]
    fn close_and_identity_reset_drop_the_page_but_only_reset_the_pick_on_identity() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &page(vec![entry("a", AppRemoteEntryKind::File, false)], false),
        );
        store.toggle_select("/work/a");
        store.close();
        assert!(!store.is_open());
        assert!(store.snapshot().entries.is_empty());
        assert_eq!(store.snapshot().selected_paths, vec!["/work/a".to_owned()]);
        assert_eq!(store.snapshot().load_state, AppRemoteBrowserLoadState::Idle);
        assert!(store.begin_load().is_none());
        assert!(store.begin_search().is_none());
        assert!(store.select_anchor(AppRemoteBrowserAnchor::Home).is_none());

        let revision = store.revision();
        store.reset_identity();
        assert!(store.revision() > revision);
        assert!(store.snapshot().selected_paths.is_empty());
        assert!(store.snapshot().current_path.is_empty());
        assert!(store.snapshot().host_id.is_empty());
    }

    #[test]
    fn removing_the_host_clears_only_that_projection() {
        let mut store = open_store();
        store.clear_hosts(&["other".to_owned()]);
        assert!(store.is_open());
        store.clear_hosts(&["host".to_owned()]);
        assert!(!store.is_open());
        assert!(store.snapshot().selected_paths.is_empty());
        assert!(store.snapshot().current_path.is_empty());
    }

    #[test]
    fn search_results_replace_the_entry_projection() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(token, &page(Vec::new(), false));
        assert!(store.set_search_query("read"));
        assert_eq!(store.snapshot().search_query, "read");
        let token = store.begin_search().expect("search token");
        assert!(store.apply_search(
            token,
            &WorkspaceSearchPage {
                canonical_root: "/work".to_owned(),
                entries: vec![entry("readme.md", AppRemoteEntryKind::File, false)],
                truncated: true,
            }
        ));
        assert_eq!(store.snapshot().entries.len(), 1);
        assert_eq!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert!(store.set_search_query(""));
        store.begin_load().expect("directory reload");
    }

    #[test]
    fn a_directory_page_leaves_the_search_field_to_explicit_transitions() {
        let mut store = open_store();
        let first = store.begin_load().expect("initial load");
        assert!(store.apply_directory(
            first,
            &page(vec![entry("a.rs", AppRemoteEntryKind::File, false)], false),
        ));
        assert!(store.set_search_query("read"));

        // A directory read that gets its token while the query is live (for
        // example a refresh whose context was captured before the query was
        // typed) must not wipe the query when its page lands.
        let refresh = store.begin_refresh().expect("refresh token");
        assert!(store.apply_directory(
            refresh,
            &page(vec![entry("b.rs", AppRemoteEntryKind::File, false)], false),
        ));
        assert_eq!(
            store.snapshot().search_query,
            "read",
            "an accepted directory page must not clear a query the user typed"
        );
        assert_eq!(
            store.snapshot().entries.len(),
            1,
            "the directory page itself is still applied"
        );

        // A query accepted after a read began invalidates that read's token, so
        // the older directory page is rejected and the query survives.
        let token = store.begin_load().expect("reload token");
        assert!(store.set_search_query("readme"));
        assert!(
            !store.apply_directory(
                token,
                &page(vec![entry("c.rs", AppRemoteEntryKind::File, false)], false),
            ),
            "the search query invalidates the in-flight directory read"
        );
        assert_eq!(store.snapshot().search_query, "readme");

        // Explicit transitions keep owning the clear: CreateFolder calls
        // `set_search_query("")` before its directory refresh.
        assert!(store.set_search_query(""));
        assert_eq!(store.snapshot().search_query, "");
        let explicit = store.begin_refresh().expect("explicit directory refresh");
        assert!(store.apply_directory(
            explicit,
            &page(
                vec![entry("new-folder", AppRemoteEntryKind::Directory, false)],
                false
            ),
        ));
        assert_eq!(store.snapshot().search_query, "");
        assert_eq!(store.snapshot().entries.len(), 1);
    }

    #[test]
    fn a_home_listing_switches_the_anchor_to_home() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &DirectoryPage {
                canonical_path: "/Users/me/docs".to_owned(),
                home_path: "/Users/me".to_owned(),
                ..page(Vec::new(), false)
            },
        );
        assert_eq!(store.snapshot().anchor, AppRemoteBrowserAnchor::Home);
    }

    #[test]
    fn workspace_inside_home_keeps_workspace_anchor() {
        let mut store = RemoteBrowserStore::default();
        store.open(
            "host",
            "Host",
            AppRemoteBrowserMode::MultiSelectReference,
            Some("/Users/me/workspace/app".to_owned()),
            None,
            Vec::new(),
            Vec::new(),
            true,
            true,
        );
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &DirectoryPage {
                canonical_path: "/Users/me/workspace/app/src".to_owned(),
                home_path: "/Users/me".to_owned(),
                ..page(Vec::new(), false)
            },
        );
        assert_eq!(store.snapshot().anchor, AppRemoteBrowserAnchor::Workspace);
    }

    #[test]
    fn begin_refresh_keeps_loaded_state_mounted_and_search_preserves_current_path() {
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        store.apply_directory(
            token,
            &DirectoryPage {
                canonical_path: "/work/sub".to_owned(),
                home_path: "/Users/me".to_owned(),
                ..page(vec![entry("a.rs", AppRemoteEntryKind::File, false)], false)
            },
        );
        let refresh_token = store.begin_refresh().expect("refresh token");
        assert!(store.snapshot().refreshing);
        assert!(matches!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Loaded { .. }
        ));
        assert_eq!(store.snapshot().entries.len(), 1);
        assert!(store.apply_directory(
            refresh_token,
            &DirectoryPage {
                canonical_path: "/work/sub".to_owned(),
                home_path: "/Users/me".to_owned(),
                ..page(vec![entry("b.rs", AppRemoteEntryKind::File, false)], false)
            },
        ));
        assert!(!store.snapshot().refreshing);

        assert!(store.set_search_query("readme"));
        let search_token = store.begin_search().expect("search token");
        assert!(store.snapshot().refreshing);
        assert!(matches!(
            store.snapshot().load_state,
            AppRemoteBrowserLoadState::Loaded { .. }
        ));
        assert!(store.apply_search(
            search_token,
            &WorkspaceSearchPage {
                canonical_root: "/work".to_owned(),
                entries: vec![entry("readme.md", AppRemoteEntryKind::File, false)],
                truncated: false,
            }
        ));
        assert_eq!(store.snapshot().current_path, "/work/sub");
    }

    #[test]
    fn skipped_host_reads_without_browse_capability_never_leave_loaded() {
        let loaded_page = || page(vec![entry("a.rs", AppRemoteEntryKind::File, false)], false);
        let mut store = open_store();
        let token = store.begin_load().expect("token");
        assert!(store.apply_directory(token, &loaded_page()));
        assert_eq!(store.snapshot().entries.len(), 1);

        // A lost capability cannot start a load; the verified listing must be
        // replaced by the typed unavailable state rather than left loaded.
        store.update_capabilities(false, false);
        assert!(store.begin_load().is_none());
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.load_state,
            AppRemoteBrowserLoadState::Failed {
                message: "unsupported_capability".to_owned()
            }
        );
        assert!(snapshot.entries.is_empty());
        assert!(!snapshot.refreshing);

        // The same rule holds for in-place refresh of a verified listing.
        store.update_capabilities(true, true);
        let token = store.begin_load().expect("reload");
        assert!(store.apply_directory(token, &loaded_page()));
        assert_eq!(store.snapshot().entries.len(), 1);
        store.update_capabilities(false, false);
        assert!(store.begin_refresh().is_none());
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.load_state,
            AppRemoteBrowserLoadState::Failed {
                message: "unsupported_capability".to_owned()
            }
        );
        assert!(snapshot.entries.is_empty());
        assert!(!snapshot.refreshing);

        // And for a search started after the capability disappeared.
        store.update_capabilities(true, true);
        let token = store.begin_load().expect("reload for search");
        assert!(store.apply_directory(token, &loaded_page()));
        store.update_capabilities(false, false);
        assert!(store.begin_search().is_none());
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.load_state,
            AppRemoteBrowserLoadState::Failed {
                message: "unsupported_capability".to_owned()
            }
        );
        assert!(snapshot.entries.is_empty());
        assert!(!snapshot.refreshing);
    }
}
