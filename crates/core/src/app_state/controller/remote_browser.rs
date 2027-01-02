//! Remote Host filesystem browser handlers (Phase 2 Loop 1).
//!
//! Capability probe, directory read, workspace search, directory creation and
//! selection application live here; the store only applies fenced transitions.

use super::*;
use crate::app_state::backend::RemoteFsCapabilities;
use crate::app_state::snapshot::{
    AppRemoteBrowserAnchor, AppRemoteBrowserFilter, AppRemoteBrowserLoadState, AppRemoteBrowserMode,
};
use crate::app_state::stores::op_fence::OpToken;

/// Entry bound Core asks the Host for. The Host clamps to its own maximum.
const DIRECTORY_LIMIT: u32 = 500;
/// Entry bound for `@`/browser workspace search. The Host clamps to 50.
const SEARCH_LIMIT: u32 = 50;

impl AppController {
    pub(super) fn host_display_name(&self, host_id: &str) -> String {
        let state = self.shared.state.lock().expect("app state");
        state
            .shell
            .host_row(host_id)
            .map(|host| {
                if host.display_name.trim().is_empty() {
                    host.host_id.clone()
                } else {
                    host.display_name
                }
            })
            .unwrap_or_else(|| host_id.to_owned())
    }

    fn host_is_online(&self, host_id: &str) -> bool {
        let state = self.shared.state.lock().expect("app state");
        state
            .shell
            .host_row(host_id)
            .is_some_and(|host| host.online)
    }

    /// Project the typed offline state for a Host-backed browser transition
    /// that cannot start a read because the Host is confirmed offline.
    fn project_remote_browser_offline(&self) {
        self.shared.update(|state| {
            state
                .remote_browser
                .project_unavailable(remote_browser_offline_state());
        });
    }

    /// Invalidate any debounced search that has not reached the Host yet.
    ///
    /// Every browser transition that replaces or closes the projected listing
    /// advances this sequence. A debounced search captured before the
    /// transition observes the change after its sleep and exits without
    /// starting an RPC or minting a newer fence token that would let stale
    /// old-directory results overwrite the newer listing.
    fn invalidate_pending_remote_search(&self) -> u64 {
        self.shared
            .remote_browser_search_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1
    }

    /// Read the optional remote filesystem capabilities of one Host.
    ///
    /// The error is returned unchanged so callers can tell a Host that
    /// answered `browse=false` apart from one that could not be reached.
    async fn remote_fs_capabilities(&self, host_id: &str) -> AppResult<RemoteFsCapabilities> {
        self.shared
            .backend
            .remote_fs_capabilities(host_id)
            .await
            .map_err(AppError::from)
    }

    /// Read one directory with a generation-fenced token.
    ///
    /// When `in_place` is true and a listing is already loaded, keeps the
    /// listing mounted (`refreshing = true`) instead of flashing a full-screen
    /// loading state.
    async fn read_remote_directory(&self, host_id: &str, path: &str, in_place: bool) {
        let token = self.shared.update(|state| {
            if in_place {
                state.remote_browser.begin_refresh()
            } else {
                state.remote_browser.begin_load()
            }
        });
        let Some(token) = token else {
            return;
        };
        self.read_remote_directory_with_token(host_id, path, token)
            .await;
    }

    /// Await one already-fenced directory read. The token was minted under the
    /// state lock by the caller so a stale request can never supersede a newer
    /// search/transition that arrived between minting and the Host call.
    async fn read_remote_directory_with_token(&self, host_id: &str, path: &str, token: OpToken) {
        match self
            .shared
            .backend
            .list_directory(host_id, path, true, DIRECTORY_LIMIT, None)
            .await
        {
            Ok(page) => {
                self.shared.update(|state| {
                    state.remote_browser.apply_directory(token, &page);
                });
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state.remote_browser.fail(token, &error);
                });
            }
        }
    }

    /// Read one bounded workspace search with a generation-fenced token.
    async fn read_remote_search(&self, host_id: &str, root: &str, query: &str) {
        let token = self
            .shared
            .update(|state| state.remote_browser.begin_search());
        let Some(token) = token else {
            return;
        };
        self.read_remote_search_with_token(host_id, root, query, token)
            .await;
    }

    async fn read_remote_search_with_token(
        &self,
        host_id: &str,
        root: &str,
        query: &str,
        token: OpToken,
    ) {
        match self
            .shared
            .backend
            .search_workspace_files(host_id, root, query, SEARCH_LIMIT)
            .await
        {
            Ok(page) => {
                self.shared.update(|state| {
                    state.remote_browser.apply_search(token, &page);
                });
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state.remote_browser.fail(token, &error);
                });
            }
        }
    }

    /// True while the browser still matches the context a Refresh captured
    /// before its capability probe and no newer search/transition has started.
    fn refresh_is_current(
        &self,
        state: &crate::app_state::stores::AppState,
        refresh_seq: u64,
        host_id: &str,
        query: &str,
    ) -> bool {
        self.shared
            .remote_browser_search_seq
            .load(std::sync::atomic::Ordering::SeqCst)
            == refresh_seq
            && state.remote_browser.is_open()
            && !state.remote_browser.is_viewing_recent()
            && state.remote_browser.host_id() == host_id
            && state.remote_browser.search_query() == query
    }

    pub(super) async fn remote_browser_refresh(&self) -> AppResult<()> {
        enum RefreshStart {
            /// A newer search/transition took ownership while we were probing.
            Abort,
            /// The unsupported state was already projected.
            Handled,
            Directory(OpToken),
            Search {
                token: OpToken,
                root: String,
            },
        }

        let context = {
            let state = self.shared.state.lock().expect("app state");
            if !state.remote_browser.is_open() {
                return Ok(());
            }
            if state.remote_browser.is_viewing_recent() {
                return Ok(());
            }
            (
                state.remote_browser.host_id().to_owned(),
                state.remote_browser.current_path().to_owned(),
                state.remote_browser.workspace_path().map(str::to_owned),
                state.remote_browser.search_query().to_owned(),
                state.remote_browser.anchor(),
            )
        };
        let (host_id, current_path, workspace, query, anchor) = context;
        // Refresh re-runs the active query (or directory) immediately; it
        // supersedes any debounced search still waiting to start, so that
        // search must not issue a duplicate RPC once it wakes. The returned
        // sequence is Refresh's ownership token: a search or transition that
        // starts while the capability probe is in flight advances it, and this
        // refresh then abandons its captured context instead of overwriting
        // the newer intent with an old directory/query read.
        let refresh_seq = self.invalidate_pending_remote_search();
        // The Workspace anchor is the browser's default root. A stored empty
        // path (for example a projection seeded before the resolved workspace
        // was written to `current_path`) must retry the workspace itself, not
        // send an empty path that the Host resolves to `$HOME`. Explicit Home
        // or Recent selections keep their own semantics.
        let path = if current_path.is_empty() && anchor == AppRemoteBrowserAnchor::Workspace {
            workspace.clone().unwrap_or_default()
        } else {
            current_path
        };
        if !self.host_is_online(&host_id) {
            self.project_remote_browser_offline();
            return Ok(());
        }
        let capabilities = match self.remote_fs_capabilities(&host_id).await {
            Ok(capabilities) => capabilities,
            Err(error) => {
                self.shared.update(|state| {
                    if !self.refresh_is_current(state, refresh_seq, &host_id, &query) {
                        return;
                    }
                    project_remote_browser_probe_error_state(state, &error);
                });
                return Ok(());
            }
        };
        // Re-check ownership and mint the read's fence token under the same
        // state lock. If the user typed a search or a transition replaced the
        // browser while the probe was pending, that newer operation owns the
        // projection and this refresh does not issue a stale read.
        let start = self.shared.update(|state| {
            if !self.refresh_is_current(state, refresh_seq, &host_id, &query) {
                return RefreshStart::Abort;
            }
            state
                .remote_browser
                .update_capabilities(capabilities.browse, capabilities.mkdir);
            if !capabilities.browse {
                state
                    .remote_browser
                    .project_unavailable(remote_browser_unsupported_state());
                return RefreshStart::Handled;
            }
            if query.is_empty() {
                match state.remote_browser.begin_refresh() {
                    Some(token) => RefreshStart::Directory(token),
                    None => RefreshStart::Abort,
                }
            } else {
                let root = if path.is_empty() {
                    workspace.clone().unwrap_or_default()
                } else {
                    path.clone()
                };
                match state.remote_browser.begin_search() {
                    Some(token) => RefreshStart::Search { token, root },
                    None => RefreshStart::Abort,
                }
            }
        });
        match start {
            RefreshStart::Abort | RefreshStart::Handled => {}
            RefreshStart::Directory(token) => {
                self.read_remote_directory_with_token(&host_id, &path, token)
                    .await;
            }
            RefreshStart::Search { token, root } => {
                self.read_remote_search_with_token(&host_id, &root, &query, token)
                    .await;
            }
        }
        Ok(())
    }

    pub(super) async fn remote_browser_load_more(&self) -> AppResult<()> {
        let request = self.shared.update(|state| {
            let host_id = state.remote_browser.host_id().to_owned();
            let path = state.remote_browser.current_path().to_owned();
            state
                .remote_browser
                .begin_load_more()
                .map(|(token, cursor)| (host_id, path, token, cursor))
        });
        let Some((host_id, path, token, cursor)) = request else {
            return Ok(());
        };
        match self
            .shared
            .backend
            .list_directory(&host_id, &path, true, DIRECTORY_LIMIT, Some(&cursor))
            .await
        {
            Ok(page) => {
                self.shared.update(|state| {
                    state.remote_browser.apply_directory_page(token, &page);
                });
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state.remote_browser.fail_load_more(token, &error);
                });
            }
        }
        Ok(())
    }

    pub(super) async fn open_remote_browser(
        &self,
        host_id: &str,
        mode: AppRemoteBrowserMode,
        initial_path: Option<String>,
        workspace_path: Option<String>,
        initial_selected_paths: Vec<String>,
    ) -> AppResult<()> {
        // A pending debounced search belongs to the previous browser session
        // (possibly another Host or directory). The new Open owns the page and
        // fences itself across the capability-probe await below so a Close or
        // newer Open cannot be overwritten by a stale probe completion.
        let open_seq = self.invalidate_pending_remote_search();
        let host_name = self.host_display_name(host_id);
        let online = self.host_is_online(host_id);
        // Bind an open multi-select page to the conversation that requested it
        // before any capability/directory await, so switching conversations
        // while Open is in flight cannot retarget a later ApplySelection.
        let target_session = if mode == AppRemoteBrowserMode::MultiSelectReference {
            self.shared
                .state
                .lock()
                .expect("app state")
                .conversation
                .session()
                .cloned()
        } else {
            None
        };
        // Keep a failed probe intact: only a completed probe that reports
        // `browse=false` (or an explicit unsupported/protocol answer) means
        // remote browsing is unsupported. Timeout/offline/unavailable probes
        // are transient Host failures with their own typed state and Retry.
        let capability_result = if online {
            Some(self.remote_fs_capabilities(host_id).await)
        } else {
            None
        };
        let (resolved_workspace, seeded_recent_paths) = {
            let state = self.shared.state.lock().expect("app state");
            let explicit_workspace = workspace_path.filter(|cwd| !cwd.trim().is_empty());
            let resolved_workspace = explicit_workspace.or_else(|| {
                let session = state.conversation.snapshot().session?;
                if session.host_id != host_id {
                    return None;
                }
                state
                    .session_list
                    .visible_row(&session.host_id, &session.session_id)
                    .map(|row| row.cwd.clone())
                    .filter(|cwd| !cwd.trim().is_empty())
            });
            let mut seeded: Vec<String> = Vec::new();
            for row in &state.session_list.snapshot().rows {
                if row.host_id == host_id
                    && !row.cwd.trim().is_empty()
                    && !seeded.contains(&row.cwd)
                {
                    seeded.push(row.cwd.clone());
                }
            }
            (resolved_workspace, seeded)
        };
        let path = initial_path
            .clone()
            .or_else(|| resolved_workspace.clone())
            .unwrap_or_default();
        let capabilities = match capability_result {
            Some(Ok(capabilities)) => capabilities,
            Some(Err(error)) => {
                // Project the page identity (Host, mode, resolved root) and
                // typed probe error in one fenced transition so a Close or
                // newer Open that landed while probing is never overwritten.
                self.shared.update(|state| {
                    if self
                        .shared
                        .remote_browser_search_seq
                        .load(std::sync::atomic::Ordering::SeqCst)
                        != open_seq
                    {
                        return;
                    }
                    state.remote_browser.open(
                        host_id,
                        &host_name,
                        mode,
                        resolved_workspace,
                        Some(path.clone()),
                        initial_selected_paths,
                        seeded_recent_paths,
                        false,
                        false,
                    );
                    state
                        .remote_browser
                        .set_target_session(target_session.clone());
                    project_remote_browser_probe_error_state(state, &error);
                });
                return Ok(());
            }
            None => RemoteFsCapabilities::default(),
        };
        // Persist the resolved initial directory and mint the initial load
        // token (or project offline/unsupported) under one sequence-fenced
        // state lock. Offline opens and transiently failed reads keep the
        // intended root for Retry, and a Close or newer Open while probing
        // supersedes this Open cleanly.
        let token = self.shared.update(|state| {
            if self
                .shared
                .remote_browser_search_seq
                .load(std::sync::atomic::Ordering::SeqCst)
                != open_seq
            {
                return None;
            }
            state.remote_browser.open(
                host_id,
                &host_name,
                mode,
                resolved_workspace,
                Some(path.clone()),
                initial_selected_paths,
                seeded_recent_paths,
                capabilities.browse,
                capabilities.mkdir,
            );
            state
                .remote_browser
                .set_target_session(target_session.clone());
            if !online {
                state
                    .remote_browser
                    .project_unavailable(remote_browser_offline_state());
                return None;
            }
            if !capabilities.browse {
                state
                    .remote_browser
                    .project_unavailable(remote_browser_unsupported_state());
                return None;
            }
            state.remote_browser.begin_load()
        });
        if let Some(token) = token {
            self.read_remote_directory_with_token(host_id, &path, token)
                .await;
        }
        Ok(())
    }

    pub(super) async fn remote_browser_navigate(&self, path: &str) -> AppResult<()> {
        // Navigating replaces the listing; an in-flight debounced search from
        // the previous directory must not later repaint it.
        self.invalidate_pending_remote_search();
        let Some((host_id, can_browse, online)) = self.shared.update(|state| {
            if !state.remote_browser.navigate(path) {
                return None;
            }
            let host_id = state.remote_browser.host_id().to_owned();
            let online = state
                .shell
                .host_row(&host_id)
                .is_some_and(|host| host.online);
            let can_browse = state.remote_browser.can_browse();
            // Fold the preflight outcome into the same store transition that
            // clears the previous listing, so observers never see an
            // intermediate `.loaded` + empty-entries snapshot for the new path.
            if !online {
                state
                    .remote_browser
                    .project_unavailable(remote_browser_offline_state());
            } else if !can_browse {
                state
                    .remote_browser
                    .project_unavailable(remote_browser_unsupported_state());
            }
            Some((host_id, can_browse, online))
        }) else {
            return Err(AppError::new(ErrorCode::NotOpen));
        };
        if !online || !can_browse {
            return Ok(());
        }
        self.read_remote_directory(&host_id, path, false).await;
        Ok(())
    }

    pub(super) async fn remote_browser_select_anchor(
        &self,
        anchor: crate::app_state::snapshot::AppRemoteBrowserAnchor,
    ) -> AppResult<()> {
        // Switching anchors replaces the listing; cancel any pending search
        // captured against the previous root.
        self.invalidate_pending_remote_search();
        let (is_open, target) = self.shared.update(|state| {
            if !state.remote_browser.is_open() {
                return (false, None);
            }
            let selected = state.remote_browser.select_anchor(anchor);
            let Some(target) = selected else {
                return (true, None);
            };
            let host_id = state.remote_browser.host_id().to_owned();
            let online = state
                .shell
                .host_row(&host_id)
                .is_some_and(|host| host.online);
            let can_browse = state.remote_browser.can_browse();
            // Project a skipped Host read in the same transition as the anchor
            // switch so a cleared listing is never published as `.loaded`.
            if !online {
                state
                    .remote_browser
                    .project_unavailable(remote_browser_offline_state());
                (true, None)
            } else if !can_browse {
                state
                    .remote_browser
                    .project_unavailable(remote_browser_unsupported_state());
                (true, None)
            } else {
                (true, Some((host_id, target)))
            }
        });
        if !is_open {
            return Err(AppError::new(ErrorCode::NotOpen));
        }
        if let Some((host_id, target)) = target {
            self.read_remote_directory(&host_id, &target, false).await;
        }
        Ok(())
    }

    pub(super) async fn remote_browser_search(&self, query: &str) -> AppResult<()> {
        let Some((host_id, root, query, can_browse, viewing_recent)) =
            self.shared.update(|state| {
                if !state.remote_browser.is_open() {
                    return None;
                }
                state.remote_browser.set_search_query(query);
                let current = state.remote_browser.current_path().to_owned();
                let root = if !current.is_empty() {
                    current
                } else {
                    state
                        .remote_browser
                        .workspace_path()
                        .map(str::to_owned)
                        .unwrap_or_default()
                };
                Some((
                    state.remote_browser.host_id().to_owned(),
                    root,
                    query.to_owned(),
                    state.remote_browser.can_browse(),
                    state.remote_browser.is_viewing_recent(),
                ))
            })
        else {
            return Err(AppError::new(ErrorCode::NotOpen));
        };
        if viewing_recent || !can_browse {
            return Ok(());
        }
        let search_seq = self
            .shared
            .remote_browser_search_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if query.is_empty() {
            self.read_remote_directory(&host_id, &root, true).await;
        } else {
            tokio::time::sleep(Duration::from_millis(120)).await;
            if self
                .shared
                .remote_browser_search_seq
                .load(std::sync::atomic::Ordering::SeqCst)
                != search_seq
            {
                return Ok(());
            }
            // A transition that changed the browser without advancing the
            // sequence (or any state change racing the sleep) still makes the
            // captured Host/root/query stale. Only search when the browser is
            // still open on exactly the target captured before the debounce.
            let still_current = {
                let state = self.shared.state.lock().expect("app state");
                let browser = &state.remote_browser;
                let current = browser.current_path();
                let root_now = if !current.is_empty() {
                    current.to_owned()
                } else {
                    browser
                        .workspace_path()
                        .map(str::to_owned)
                        .unwrap_or_default()
                };
                browser.is_open()
                    && browser.host_id() == host_id
                    && browser.search_query() == query
                    && root_now == root
                    && browser.can_browse()
                    && !browser.is_viewing_recent()
            };
            if !still_current {
                return Ok(());
            }
            self.read_remote_search(&host_id, &root, &query).await;
        }
        Ok(())
    }

    pub(super) fn remote_browser_set_filter(
        &self,
        filter: AppRemoteBrowserFilter,
    ) -> AppResult<()> {
        self.shared
            .update(|state| state.remote_browser.set_filter(filter));
        Ok(())
    }

    pub(super) fn remote_browser_toggle_select(&self, path: &str) -> AppResult<()> {
        let toggled = self
            .shared
            .update(|state| state.remote_browser.toggle_select(path));
        if !toggled {
            return Err(AppError::new(ErrorCode::NotOpen));
        }
        Ok(())
    }

    pub(super) fn remote_browser_clear_selection(&self) -> AppResult<()> {
        self.shared
            .update(|state| state.remote_browser.clear_selection());
        Ok(())
    }

    pub(super) async fn remote_browser_create_folder(&self, name: &str) -> AppResult<()> {
        validate_folder_name(name)?;
        let (target, _) = self.shared.mutate(|state| {
            state.remote_browser.is_open().then(|| {
                (
                    state.remote_browser.host_id().to_owned(),
                    state.remote_browser.current_path().to_owned(),
                )
            })
        });
        let Some((host_id, parent)) = target else {
            return Err(AppError::new(ErrorCode::NotOpen));
        };
        if !self
            .shared
            .state
            .lock()
            .expect("app state")
            .remote_browser
            .can_browse()
        {
            return Err(AppError::new(ErrorCode::Unsupported));
        }
        self.shared
            .backend
            .create_directory(&host_id, &parent, name)
            .await
            .map_err(AppError::from)?;
        // Re-verify the browser is still open on the same Host and directory
        // under one state lock before clearing the search query and refreshing:
        // if the user navigated away, switched Hosts, or closed the browser
        // while `create_directory` was in flight, do not clobber the newer view.
        let token = self.shared.update(|state| {
            if !state.remote_browser.is_open()
                || state.remote_browser.is_viewing_recent()
                || state.remote_browser.host_id() != host_id
                || state.remote_browser.current_path() != parent
            {
                return None;
            }
            self.invalidate_pending_remote_search();
            state.remote_browser.set_search_query("");
            state.remote_browser.begin_refresh()
        });
        if let Some(token) = token {
            self.read_remote_directory_with_token(&host_id, &parent, token)
                .await;
        }
        Ok(())
    }

    /// Apply the picker value and close the page.
    ///
    /// Only an open page has a pending pick to apply. An `ApplySelection` that
    /// arrives after the page closed (a duplicate tap racing the first apply,
    /// or a late direct Core/FFI dispatch) is rejected with `NotOpen` instead
    /// of being read as an authoritative empty multi-select selection, which
    /// would clear the draft's remote references. An open multi-select page
    /// with an empty selection still applies the empty set, preserving the
    /// `allowEmptyConfirm` "uncheck all" contract.
    pub(super) fn remote_browser_apply_selection(&self) -> AppResult<()> {
        let mode = {
            let state = self.shared.state.lock().expect("app state");
            if !state.remote_browser.is_open() {
                return Err(AppError::new(ErrorCode::NotOpen));
            }
            state.remote_browser.snapshot().mode
        };
        // Resolve a multi-select target before consuming the picker value: a
        // stale scoped target or a closed conversation must reject the apply
        // without closing the page or dropping its selection. Single-directory
        // picks (session create) legitimately apply without an open
        // conversation.
        let scope = if mode == AppRemoteBrowserMode::MultiSelectReference {
            Some(self.session_scope()?)
        } else {
            None
        };
        self.shared.update(|state| -> AppResult<()> {
            // Re-check the page under the same state lock that consumes it so
            // a concurrent apply/close/open cannot slip between the preflight
            // above and this transition.
            if !state.remote_browser.is_open() || state.remote_browser.snapshot().mode != mode {
                return Err(AppError::new(ErrorCode::NotOpen));
            }
            let (session, generation) = match scope {
                Some(scope) => scope,
                None => {
                    // Single-directory: record the chosen directory and close.
                    // Draft remote references are not involved in this mode.
                    if state.remote_browser.apply_selection().is_none() {
                        return Err(AppError::new(ErrorCode::NotOpen));
                    }
                    return Ok(());
                }
            };
            // Multi-select refs enter this conversation's draft; a picker
            // opened for another Host must not leak its paths here.
            if state.remote_browser.host_id() != session.host_id.as_str() {
                return Err(AppError::new(ErrorCode::NotOpen));
            }
            // A picker opened from another conversation must not apply its
            // selection to the conversation that happens to be open now.
            if state
                .remote_browser
                .target_session()
                .is_some_and(|target| target != &session)
            {
                return Err(AppError::new(ErrorCode::NotOpen));
            }
            if !state.conversation.is_current(generation, &session) {
                return Err(AppError::new(ErrorCode::NotOpen));
            }
            let Some(refs) = state.remote_browser.apply_selection() else {
                return Err(AppError::new(ErrorCode::NotOpen));
            };
            let draft_before = state.conversation.draft().map(str::to_owned);
            state.conversation.apply_remote_browser_refs(refs);
            if state.conversation.draft() != draft_before.as_deref() {
                // Inserting an `@path` mention rewrites the draft and
                // dismisses the popup: an in-flight probe for the old
                // `@query` is stale.
                self.shared
                    .composer_input_seq
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            super::sync_conversation_session_list(state, &session);
            Ok(())
        })
    }

    pub(super) fn close_remote_browser(&self) -> AppResult<()> {
        self.invalidate_pending_remote_search();
        self.shared.update(|state| state.remote_browser.close());
        Ok(())
    }
}

fn validate_folder_name(name: &str) -> AppResult<()> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 255
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\'])
        || trimmed.chars().any(char::is_control)
    {
        return Err(AppError::new(ErrorCode::InvalidInput));
    }
    Ok(())
}

/// Project one failed capability probe into the browser store. Shared by the
/// unconditional Open projection and Refresh's ownership-checked projection.
fn project_remote_browser_probe_error_state(
    state: &mut crate::app_state::stores::AppState,
    error: &AppError,
) {
    if matches!(
        error.code,
        ErrorCode::Unsupported | ErrorCode::ProtocolIncompatible
    ) {
        state.remote_browser.update_capabilities(false, false);
        state
            .remote_browser
            .project_unavailable(remote_browser_unsupported_state());
        return;
    }
    let load_state = crate::app_state::stores::remote_browser::load_state_for_error(error);
    state.remote_browser.project_unavailable(load_state);
}

fn remote_browser_offline_state() -> AppRemoteBrowserLoadState {
    AppRemoteBrowserLoadState::Offline {
        message: ErrorCode::HostOffline.as_str().to_owned(),
    }
}

fn remote_browser_unsupported_state() -> AppRemoteBrowserLoadState {
    AppRemoteBrowserLoadState::Failed {
        message: ErrorCode::Unsupported.as_str().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::action::RemoteBrowserAction;
    use crate::app_state::snapshot::{
        AppRemoteBrowserAnchor, AppRemoteEntryKind, RemoteBrowserSnapshot,
    };

    fn browser_snapshot(controller: &AppController) -> RemoteBrowserSnapshot {
        match controller.snapshot(StoreScope::RemoteBrowser) {
            StoreSnapshot::RemoteBrowser(snapshot) => snapshot,
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    async fn dispatch_browser(
        controller: &AppController,
        action: RemoteBrowserAction,
    ) -> AppResult<()> {
        controller
            .dispatch(AppAction::RemoteBrowser { action })
            .await
    }

    fn offline(message: &str) -> AppRemoteBrowserLoadState {
        AppRemoteBrowserLoadState::Offline {
            message: message.to_owned(),
        }
    }

    fn unsupported() -> AppRemoteBrowserLoadState {
        AppRemoteBrowserLoadState::Failed {
            message: ErrorCode::Unsupported.as_str().to_owned(),
        }
    }

    #[test]
    fn folder_names_are_validated_before_the_host_call() {
        assert!(validate_folder_name("new-folder").is_ok());
        assert!(validate_folder_name("日本語").is_ok());
        for invalid in ["", "   ", ".", "..", "a/b", r"a\b", "nul\u{0}", "../escape"] {
            assert!(
                validate_folder_name(invalid).is_err(),
                "{invalid:?} must be rejected"
            );
        }
        let long = "x".repeat(256);
        assert!(validate_folder_name(&long).is_err());
    }

    #[tokio::test]
    async fn offline_anchor_switch_from_recent_to_workspace_projects_offline_not_empty_loaded() {
        let controller =
            AppController::for_scenario("picker.remote-browser-offline").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Open {
                host_id: "host-local".to_owned(),
                mode: AppRemoteBrowserMode::SingleDirectory,
                initial_path: Some("/Users/me/whalerein".to_owned()),
                workspace_path: Some("/Users/me/whalerein".to_owned()),
                initial_selected_paths: Vec::new(),
            },
        )
        .await
        .expect("open offline");
        let opened = browser_snapshot(&controller);
        assert_eq!(opened.load_state, offline("host_offline"));
        assert!(opened.entries.is_empty());

        // Recent is a local list and may be projected as loaded without a read.
        dispatch_browser(
            &controller,
            RemoteBrowserAction::SelectAnchor {
                anchor: AppRemoteBrowserAnchor::Recent,
            },
        )
        .await
        .expect("recent");
        let recent = browser_snapshot(&controller);
        assert_eq!(
            recent.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert!(recent
            .entries
            .iter()
            .all(|entry| entry.kind == AppRemoteEntryKind::Directory));

        // Switching back to a Host-backed anchor cannot start a read while the
        // browser lacks browse capability; it must project the typed state
        // instead of presenting an empty "loaded" directory.
        let observed = Arc::new(Mutex::new(Vec::<RemoteBrowserSnapshot>::new()));
        let sink = Arc::clone(&observed);
        let _subscription = controller.subscribe(Arc::new(move |event: AppEvent| {
            if let AppEvent::Snapshot(StoreSnapshot::RemoteBrowser(snapshot)) = event {
                sink.lock().expect("observed").push(snapshot);
            }
        }));
        dispatch_browser(
            &controller,
            RemoteBrowserAction::SelectAnchor {
                anchor: AppRemoteBrowserAnchor::Workspace,
            },
        )
        .await
        .expect("workspace");
        let workspace = browser_snapshot(&controller);
        assert_eq!(workspace.current_path, "/Users/me/whalerein");
        assert!(workspace.entries.is_empty());
        assert_eq!(
            workspace.load_state,
            offline("host_offline"),
            "unread Host directory must not remain .loaded; got {:?}",
            workspace.load_state
        );
        let events = observed.lock().expect("observed");
        assert!(
            !events.is_empty()
                && events.iter().all(|snapshot| !matches!(
                    snapshot.load_state,
                    AppRemoteBrowserLoadState::Loaded { .. }
                ) || !snapshot.entries.is_empty()),
            "anchor switch must not publish an intermediate empty .loaded snapshot: {:?}",
            *events
        );
    }

    #[tokio::test]
    async fn navigate_while_host_is_offline_projects_offline_and_refresh_recovers_when_online() {
        let scenario =
            crate::app_state::scenario::scenario_by_id("picker.remote-browser-workspace")
                .expect("scenario");
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        let initial = browser_snapshot(&controller);
        assert_eq!(initial.entries.len(), 3);
        assert_eq!(
            initial.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );

        // The Host drops offline while the verified listing is still mounted.
        let mut dropped = scenario.shell.clone();
        for host in &mut dropped.hosts {
            host.online = false;
        }
        controller.shared.update(|state| state.shell.apply(dropped));
        let mounted = browser_snapshot(&controller);
        assert_eq!(mounted.entries.len(), 3);
        assert!(matches!(
            mounted.load_state,
            AppRemoteBrowserLoadState::Loaded { .. }
        ));

        let observed = Arc::new(Mutex::new(Vec::<RemoteBrowserSnapshot>::new()));
        let sink = Arc::clone(&observed);
        let _subscription = controller.subscribe(Arc::new(move |event: AppEvent| {
            if let AppEvent::Snapshot(StoreSnapshot::RemoteBrowser(snapshot)) = event {
                sink.lock().expect("observed").push(snapshot);
            }
        }));
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Navigate {
                path: "/Users/me".to_owned(),
            },
        )
        .await
        .expect("navigate while offline");
        let navigated = browser_snapshot(&controller);
        assert_eq!(navigated.current_path, "/Users/me");
        assert!(navigated.entries.is_empty());
        assert_eq!(
            navigated.load_state,
            offline("host_offline"),
            "navigating while offline must surface .offline, not empty .loaded; got {:?}",
            navigated.load_state
        );
        {
            let events = observed.lock().expect("observed");
            assert!(
                !events.is_empty()
                    && events.iter().all(|snapshot| !matches!(
                        snapshot.load_state,
                        AppRemoteBrowserLoadState::Loaded { .. }
                    ) || !snapshot.entries.is_empty()),
                "Navigate must not publish an intermediate empty .loaded snapshot: {:?}",
                *events
            );
        }

        // Once the Host is back, refresh/Retry re-reads the requested path.
        controller
            .shared
            .update(|state| state.shell.apply(scenario.shell.clone()));
        dispatch_browser(&controller, RemoteBrowserAction::Refresh)
            .await
            .expect("refresh online");
        let refreshed = browser_snapshot(&controller);
        assert_eq!(refreshed.current_path, "/Users/me");
        assert_eq!(
            refreshed.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert!(
            !refreshed.entries.is_empty(),
            "refresh after reconnect reads /Users/me"
        );
    }

    #[tokio::test]
    async fn workspace_anchor_without_browse_capability_projects_unsupported_not_empty_loaded() {
        let scenario = crate::app_state::scenario::scenario_by_id("picker.remote-browser-offline")
            .expect("scenario");
        let controller =
            AppController::for_scenario("picker.remote-browser-offline").expect("controller");
        // Open while the Host is offline: the capability probe is skipped and
        // the browser holds can_browse=false.
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Open {
                host_id: "host-local".to_owned(),
                mode: AppRemoteBrowserMode::SingleDirectory,
                initial_path: Some("/Users/me/whalerein".to_owned()),
                workspace_path: Some("/Users/me/whalerein".to_owned()),
                initial_selected_paths: Vec::new(),
            },
        )
        .await
        .expect("open offline");
        assert_eq!(
            browser_snapshot(&controller).load_state,
            offline("host_offline")
        );

        // The Host comes back, but no refresh has re-probed capabilities yet.
        let mut online = scenario.shell.clone();
        for host in &mut online.hosts {
            host.online = true;
        }
        controller.shared.update(|state| state.shell.apply(online));

        dispatch_browser(
            &controller,
            RemoteBrowserAction::SelectAnchor {
                anchor: AppRemoteBrowserAnchor::Recent,
            },
        )
        .await
        .expect("recent");
        assert_eq!(
            browser_snapshot(&controller).load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        dispatch_browser(
            &controller,
            RemoteBrowserAction::SelectAnchor {
                anchor: AppRemoteBrowserAnchor::Workspace,
            },
        )
        .await
        .expect("workspace");
        let workspace = browser_snapshot(&controller);
        assert!(workspace.entries.is_empty());
        assert_eq!(
            workspace.load_state,
            unsupported(),
            "a skipped read without browse capability must project .failed(unsupported); got {:?}",
            workspace.load_state
        );
    }

    // --- Scripted remote-filesystem backend for deterministic browser tests ---

    use std::collections::{HashMap, VecDeque};

    use crate::api::{
        ConnectionSnapshot, DeliveryMode, DiagnosticsSnapshot, ExportManifest, ForkOutcome,
        ModelCatalog, PendingQueue, QuestionBatchInfo, SessionKey, SessionList, SessionListRequest,
        SessionModel,
    };
    use crate::app_state::backend::{
        BoxFuture, DirectoryPage, RemoteDirEntry, SessionSubscription, ShellStatus,
        WorkspaceSearchPage,
    };
    use crate::history::HistoryPage;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeFsCall {
        Capabilities(String),
        ListDirectory {
            host_id: String,
            path: String,
        },
        Search {
            host_id: String,
            root: String,
            query: String,
        },
        CreateDirectory {
            host_id: String,
            parent: String,
            name: String,
        },
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FakeFsError {
        Timeout,
        HostOffline,
        Unavailable,
        Unauthorized,
        Unsupported,
        ProtocolIncompatible,
        NotFound,
    }

    impl FakeFsError {
        fn core(self) -> CoreError {
            match self {
                Self::Timeout => CoreError::Timeout,
                Self::HostOffline => CoreError::HostOffline,
                Self::Unavailable => CoreError::Unavailable("fake remote unavailable".to_owned()),
                Self::Unauthorized => CoreError::Unauthorized,
                Self::Unsupported => CoreError::Unsupported,
                Self::ProtocolIncompatible => CoreError::ProtocolIncompatible,
                Self::NotFound => CoreError::NotFound("fake remote path missing".to_owned()),
            }
        }
    }

    /// Deterministic rendezvous for one scripted Host call. The backend
    /// signals `entered` when it reaches the gated call and then waits for the
    /// test to open `release`, so the test can act while the RPC is in flight
    /// without wall-clock sleeps.
    struct FakeGate {
        entered: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    impl FakeGate {
        fn new() -> Self {
            Self {
                entered: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
            }
        }

        async fn wait_entered(&self) {
            self.entered
                .acquire()
                .await
                .expect("gate entered permit")
                .forget();
        }

        fn open(&self) {
            self.release.add_permits(1);
        }

        async fn pass(&self) {
            self.release
                .acquire()
                .await
                .expect("gate release permit")
                .forget();
        }
    }

    /// Mutable script consumed by [`ScriptedRemoteBackend`].
    ///
    /// Happy-path reads are served from the scenario's deterministic remote
    /// filesystem; tests can inject one-shot capability-probe errors, per-path
    /// directory errors, additional hosts/directories and inspect every call.
    struct FakeRemoteFsState {
        directories: HashMap<(String, String), DirectoryPage>,
        searches: HashMap<(String, String), WorkspaceSearchPage>,
        probe_errors: VecDeque<FakeFsError>,
        list_errors: HashMap<(String, String), FakeFsError>,
        search_errors: HashMap<(String, String), FakeFsError>,
        capabilities: RemoteFsCapabilities,
        calls: Vec<FakeFsCall>,
        /// Gates the next capability probe when set (taken by that call).
        probe_gate: Option<Arc<FakeGate>>,
        /// Gates the next directory read when set (taken by that call).
        list_gate: Option<Arc<FakeGate>>,
        /// Gates the next create_directory call when set (taken by that call).
        create_dir_gate: Option<Arc<FakeGate>>,
    }

    impl FakeRemoteFsState {
        fn search_calls(&self) -> Vec<(String, String, String)> {
            self.calls
                .iter()
                .filter_map(|call| match call {
                    FakeFsCall::Search {
                        host_id,
                        root,
                        query,
                    } => Some((host_id.clone(), root.clone(), query.clone())),
                    _ => None,
                })
                .collect()
        }
    }

    struct ScriptedRemoteBackend {
        inner: Arc<dyn CoreBackend>,
        state: Arc<Mutex<FakeRemoteFsState>>,
    }

    impl CoreBackend for ScriptedRemoteBackend {
        fn load_shell(&self) -> BoxFuture<'_, CoreResult<ShellStatus>> {
            self.inner.load_shell()
        }
        fn connect_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<ConnectionSnapshot>> {
            self.inner.connect_host(host_id)
        }
        fn disconnect_host(&self, host_id: &str) {
            self.inner.disconnect_host(host_id);
        }
        fn load_session_page(
            &self,
            request: &SessionListRequest,
        ) -> BoxFuture<'_, CoreResult<SessionList>> {
            self.inner.load_session_page(request)
        }
        fn cached_session_capabilities(
            &self,
            key: &SessionKey,
        ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
            self.inner.cached_session_capabilities(key)
        }
        fn load_session_capabilities(
            &self,
            key: &SessionKey,
        ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
            self.inner.load_session_capabilities(key)
        }
        fn load_model_catalog(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
            self.inner.load_model_catalog(key)
        }
        fn read_session_model(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionModel>> {
            self.inner.read_session_model(key)
        }
        fn select_session_model(
            &self,
            key: &SessionKey,
            provider: &str,
            model: &str,
            effort: Option<&str>,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            self.inner
                .select_session_model(key, provider, model, effort)
        }
        fn create_session(
            &self,
            host_id: &str,
            input: CreateSessionInput,
            instance_id: Option<&str>,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            self.inner.create_session(host_id, input, instance_id)
        }
        fn fork_session(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ForkOutcome>> {
            self.inner.fork_session(key)
        }
        fn load_history(
            &self,
            key: &SessionKey,
            continuation: Option<String>,
        ) -> BoxFuture<'_, CoreResult<HistoryPage>> {
            self.inner.load_history(key, continuation)
        }
        fn send_message(
            &self,
            key: &SessionKey,
            text: &str,
            delivery: DeliveryMode,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            self.inner.send_message(key, text, delivery)
        }
        fn load_queue(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<PendingQueue>> {
            self.inner.load_queue(key)
        }
        fn mutate_queue(
            &self,
            key: &SessionKey,
            item_id: &str,
            action: PendingQueueAction,
            text: &str,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            self.inner.mutate_queue(key, item_id, action, text)
        }
        fn interrupt(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            self.inner.interrupt(key)
        }
        fn wait_for_quiescence(
            &self,
            key: &SessionKey,
            timeout_ms: u64,
        ) -> BoxFuture<'_, CoreResult<WaitObservation>> {
            self.inner.wait_for_quiescence(key, timeout_ms)
        }
        fn resolve_approval(
            &self,
            host_id: &str,
            approval_id: &str,
            approve: bool,
            digest: &[u8],
            version: i64,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            self.inner
                .resolve_approval(host_id, approval_id, approve, digest, version)
        }
        fn answer_questions(
            &self,
            key: &SessionKey,
            batch: &QuestionBatchInfo,
            answers: Vec<QuestionAnswer>,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            self.inner.answer_questions(key, batch, answers)
        }
        fn observe(
            &self,
            key: &SessionKey,
            interests: ObservationInterests,
        ) -> BoxFuture<'_, CoreResult<SessionSubscription>> {
            self.inner.observe(key, interests)
        }
        fn load_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
            self.inner.load_diagnostics()
        }
        fn export_diagnostics(&self, path: &str) -> BoxFuture<'_, CoreResult<ExportManifest>> {
            self.inner.export_diagnostics(path)
        }
        fn download_attachment(
            &self,
            request: AttachmentRequest,
            progress: mpsc::UnboundedSender<DownloadProgress>,
            cancellation: Cancellation,
        ) -> BoxFuture<'_, CoreResult<DownloadOutcome>> {
            self.inner
                .download_attachment(request, progress, cancellation)
        }
        fn remote_fs_capabilities(
            &self,
            host_id: &str,
        ) -> BoxFuture<'_, CoreResult<RemoteFsCapabilities>> {
            let state = Arc::clone(&self.state);
            let host_id = host_id.to_owned();
            Box::pin(async move {
                let (result, gate) = {
                    let mut state = state.lock().expect("fake remote fs");
                    state.calls.push(FakeFsCall::Capabilities(host_id));
                    let gate = state.probe_gate.take();
                    let result = if let Some(error) = state.probe_errors.pop_front() {
                        Err(error.core())
                    } else {
                        Ok(state.capabilities)
                    };
                    (result, gate)
                };
                if let Some(gate) = gate {
                    gate.entered.add_permits(1);
                    gate.pass().await;
                }
                result
            })
        }
        fn list_directory(
            &self,
            host_id: &str,
            path: &str,
            _include_hidden: bool,
            _limit: u32,
            _cursor: Option<&str>,
        ) -> BoxFuture<'_, CoreResult<DirectoryPage>> {
            let state = Arc::clone(&self.state);
            let host_id = host_id.to_owned();
            let path = path.to_owned();
            Box::pin(async move {
                let (result, gate) = {
                    let mut state = state.lock().expect("fake remote fs");
                    state.calls.push(FakeFsCall::ListDirectory {
                        host_id: host_id.clone(),
                        path: path.clone(),
                    });
                    let gate = state.list_gate.take();
                    let result = if let Some(error) = state
                        .list_errors
                        .get(&(host_id.clone(), path.clone()))
                        .copied()
                    {
                        Err(error.core())
                    } else {
                        state
                            .directories
                            .get(&(host_id, path))
                            .cloned()
                            .ok_or_else(|| {
                                CoreError::NotFound("fake remote directory missing".to_owned())
                            })
                    };
                    (result, gate)
                };
                if let Some(gate) = gate {
                    gate.entered.add_permits(1);
                    gate.pass().await;
                }
                result
            })
        }
        fn search_workspace_files(
            &self,
            host_id: &str,
            root_path: &str,
            query: &str,
            _limit: u32,
        ) -> BoxFuture<'_, CoreResult<WorkspaceSearchPage>> {
            let state = Arc::clone(&self.state);
            let host_id = host_id.to_owned();
            let root = root_path.to_owned();
            let query = query.to_owned();
            Box::pin(async move {
                let mut state = state.lock().expect("fake remote fs");
                state.calls.push(FakeFsCall::Search {
                    host_id: host_id.clone(),
                    root: root.clone(),
                    query: query.clone(),
                });
                if let Some(error) = state
                    .search_errors
                    .get(&(host_id.clone(), query.clone()))
                    .copied()
                {
                    return Err(error.core());
                }
                Ok(state
                    .searches
                    .get(&(host_id, query))
                    .cloned()
                    .unwrap_or(WorkspaceSearchPage {
                        canonical_root: root,
                        entries: Vec::new(),
                        truncated: false,
                    }))
            })
        }
        fn create_directory(
            &self,
            host_id: &str,
            parent_path: &str,
            name: &str,
        ) -> BoxFuture<'_, CoreResult<String>> {
            let state = Arc::clone(&self.state);
            let host_id = host_id.to_owned();
            let parent = parent_path.to_owned();
            let name = name.to_owned();
            Box::pin(async move {
                let gate = {
                    let mut state = state.lock().expect("fake remote fs");
                    state.calls.push(FakeFsCall::CreateDirectory {
                        host_id: host_id.clone(),
                        parent: parent.clone(),
                        name: name.clone(),
                    });
                    state.create_dir_gate.take()
                };
                if let Some(gate) = gate {
                    gate.entered.add_permits(1);
                    gate.pass().await;
                }
                let mut state = state.lock().expect("fake remote fs");
                let parent_trimmed = parent.trim_end_matches('/');
                let created = if parent_trimmed.is_empty() {
                    format!("/{name}")
                } else {
                    format!("{parent_trimmed}/{name}")
                };
                if let Some(page) = state.directories.get_mut(&(host_id, parent)) {
                    page.entries.push(RemoteDirEntry {
                        name: name.clone(),
                        full_path: created.clone(),
                        relative_path: name.clone(),
                        kind: crate::api::RemoteEntryKind::Directory,
                        is_hidden: false,
                        size_bytes: 0,
                    });
                    page.total_count = page.total_count.max(page.entries.len() as u32);
                }
                Ok(created)
            })
        }
    }

    /// Build a seeded picker controller whose remote filesystem I/O is scripted.
    fn scripted_browser(scenario_id: &str) -> (AppController, Arc<Mutex<FakeRemoteFsState>>) {
        use crate::app_state::scenario::ScenarioBackend;

        let scenario = crate::app_state::scenario::scenario_by_id(scenario_id).expect("scenario");
        let remote = scenario.remote_fs.clone().expect("scenario remote fs");
        let mut directories = HashMap::new();
        for (path, page) in &remote.directories {
            directories.insert((scenario.host_id.clone(), path.clone()), page.clone());
        }
        let mut searches = HashMap::new();
        for (query, page) in &remote.searches {
            searches.insert((scenario.host_id.clone(), query.clone()), page.clone());
        }
        let state = Arc::new(Mutex::new(FakeRemoteFsState {
            directories,
            searches,
            probe_errors: VecDeque::new(),
            list_errors: HashMap::new(),
            search_errors: HashMap::new(),
            capabilities: remote.capabilities,
            calls: Vec::new(),
            probe_gate: None,
            list_gate: None,
            create_dir_gate: None,
        }));
        let inner: Arc<dyn CoreBackend> = Arc::new(ScenarioBackend::new(scenario.clone()));
        let backend: Arc<dyn CoreBackend> = Arc::new(ScriptedRemoteBackend {
            inner,
            state: Arc::clone(&state),
        });
        let controller = AppController::with_parts(
            backend,
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            Some(scenario_id.to_owned()),
        );
        controller.seed(&scenario);
        (controller, state)
    }

    async fn open_browser(
        controller: &AppController,
        host_id: &str,
        mode: AppRemoteBrowserMode,
        initial_path: Option<&str>,
        workspace_path: Option<&str>,
    ) -> AppResult<()> {
        dispatch_browser(
            controller,
            RemoteBrowserAction::Open {
                host_id: host_id.to_owned(),
                mode,
                initial_path: initial_path.map(str::to_owned),
                workspace_path: workspace_path.map(str::to_owned),
                initial_selected_paths: Vec::new(),
            },
        )
        .await
    }

    fn entry_names(snapshot: &RemoteBrowserSnapshot) -> Vec<&str> {
        snapshot
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    fn browser_is_open(controller: &AppController) -> bool {
        controller
            .shared
            .state
            .lock()
            .expect("app state")
            .remote_browser
            .is_open()
    }

    fn draft_remote_paths(controller: &AppController) -> Vec<String> {
        match controller.snapshot(StoreScope::Conversation) {
            StoreSnapshot::Conversation(snapshot) => snapshot
                .draft_remote_refs
                .into_iter()
                .map(|reference| reference.full_path)
                .collect(),
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    fn offline_shell(scenario: &crate::app_state::scenario::Scenario) -> ShellStatus {
        let mut offline = scenario.shell.clone();
        for host in &mut offline.hosts {
            host.online = false;
        }
        offline
    }

    const WORKSPACE: &str = "/Users/me/whalerein";
    const HOME: &str = "/Users/me";

    #[tokio::test]
    async fn bp073_offline_open_keeps_resolved_workspace_and_retry_reads_it() {
        let scenario =
            crate::app_state::scenario::scenario_by_id("picker.remote-browser-workspace")
                .expect("scenario");
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close");
        let offline_status = offline_shell(&scenario);
        controller
            .shared
            .update(|state| state.shell.apply(offline_status));
        open_browser(
            &controller,
            "host-local",
            AppRemoteBrowserMode::MultiSelectReference,
            None,
            Some(WORKSPACE),
        )
        .await
        .expect("open offline");
        let opened = browser_snapshot(&controller);
        assert_eq!(
            opened.current_path, WORKSPACE,
            "offline open must keep the resolved workspace path instead of an empty path: {opened:?}"
        );
        assert_eq!(opened.load_state, offline("host_offline"));
        assert!(opened.entries.is_empty());

        // The Host comes back; Retry/Refresh must read the intended workspace,
        // never the Host user's home directory.
        controller
            .shared
            .update(|state| state.shell.apply(scenario.shell.clone()));
        dispatch_browser(&controller, RemoteBrowserAction::Refresh)
            .await
            .expect("refresh");
        let resumed = browser_snapshot(&controller);
        assert_eq!(
            resumed.current_path, WORKSPACE,
            "Retry must land on the workspace, not $HOME: {resumed:?}"
        );
        assert_eq!(resumed.anchor, AppRemoteBrowserAnchor::Workspace);
        assert_eq!(entry_names(&resumed), vec!["src", "README.md", "photo.png"]);
        assert_eq!(
            resumed.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
    }

    #[tokio::test]
    async fn bp073_offline_open_resolves_workspace_from_open_conversation_when_not_passed() {
        let scenario =
            crate::app_state::scenario::scenario_by_id("picker.remote-browser-workspace")
                .expect("scenario");
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close");
        let offline_status = offline_shell(&scenario);
        controller
            .shared
            .update(|state| state.shell.apply(offline_status));
        open_browser(
            &controller,
            "host-local",
            AppRemoteBrowserMode::MultiSelectReference,
            None,
            None,
        )
        .await
        .expect("open offline");
        let opened = browser_snapshot(&controller);
        assert_eq!(
            opened.current_path, WORKSPACE,
            "the open conversation's workspace must resolve into current_path even offline: {opened:?}"
        );
        assert_eq!(opened.workspace_path.as_deref(), Some(WORKSPACE));
        assert_eq!(opened.load_state, offline("host_offline"));

        controller
            .shared
            .update(|state| state.shell.apply(scenario.shell.clone()));
        dispatch_browser(&controller, RemoteBrowserAction::Refresh)
            .await
            .expect("refresh");
        let resumed = browser_snapshot(&controller);
        assert_eq!(resumed.current_path, WORKSPACE);
        assert_eq!(resumed.anchor, AppRemoteBrowserAnchor::Workspace);
        assert_eq!(entry_names(&resumed), vec!["src", "README.md", "photo.png"]);
    }

    #[tokio::test]
    async fn bp073_offline_single_directory_open_confirms_the_intended_workspace() {
        let scenario =
            crate::app_state::scenario::scenario_by_id("picker.remote-browser-workspace")
                .expect("scenario");
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close");
        let offline_status = offline_shell(&scenario);
        controller
            .shared
            .update(|state| state.shell.apply(offline_status));
        open_browser(
            &controller,
            "host-local",
            AppRemoteBrowserMode::SingleDirectory,
            None,
            Some(WORKSPACE),
        )
        .await
        .expect("open offline");
        let opened = browser_snapshot(&controller);
        assert_eq!(
            opened.current_path, WORKSPACE,
            "offline SingleDirectory open must expose the intended workspace cwd: {opened:?}"
        );

        // Confirming from the offline picker must never resolve the cwd to the
        // Host user's home directory (or to an empty selection).
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("apply selection");
        let applied = browser_snapshot(&controller);
        assert_eq!(
            applied.selected_paths,
            vec![WORKSPACE.to_owned()],
            "offline SingleDirectory confirm must pick the intended workspace: {applied:?}"
        );
        assert_eq!(applied.current_path, WORKSPACE);
        assert_ne!(applied.selected_paths, vec![HOME.to_owned()]);
    }

    #[tokio::test]
    async fn bp073_explicit_initial_path_wins_offline_and_on_retry() {
        let scenario =
            crate::app_state::scenario::scenario_by_id("picker.remote-browser-workspace")
                .expect("scenario");
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close");
        let offline_status = offline_shell(&scenario);
        controller
            .shared
            .update(|state| state.shell.apply(offline_status));
        open_browser(
            &controller,
            "host-local",
            AppRemoteBrowserMode::MultiSelectReference,
            Some(HOME),
            Some(WORKSPACE),
        )
        .await
        .expect("open offline");
        let opened = browser_snapshot(&controller);
        assert_eq!(
            opened.current_path, HOME,
            "an explicit initial_path must stay authoritative over the workspace: {opened:?}"
        );
        assert_eq!(opened.load_state, offline("host_offline"));

        controller
            .shared
            .update(|state| state.shell.apply(scenario.shell.clone()));
        dispatch_browser(&controller, RemoteBrowserAction::Refresh)
            .await
            .expect("refresh");
        let resumed = browser_snapshot(&controller);
        assert_eq!(resumed.current_path, HOME);
        assert_eq!(resumed.anchor, AppRemoteBrowserAnchor::Home);
        assert_eq!(
            entry_names(&resumed),
            vec!["whalerein", "Documents", "notes.md"]
        );
    }

    #[tokio::test]
    async fn bp073_online_directory_failure_keeps_resolved_workspace_for_retry() {
        for (failure, expected_state) in [
            (FakeFsError::HostOffline, offline("host_offline")),
            (
                FakeFsError::Timeout,
                AppRemoteBrowserLoadState::Failed {
                    message: "timeout".to_owned(),
                },
            ),
            (FakeFsError::Unavailable, offline("unavailable")),
        ] {
            let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
            dispatch_browser(&controller, RemoteBrowserAction::Close)
                .await
                .expect("close");
            fake.lock()
                .expect("fake")
                .list_errors
                .insert(("host-local".to_owned(), WORKSPACE.to_owned()), failure);
            // The shell row still says online, so Open probes capabilities and
            // reaches the directory read, which fails transiently.
            open_browser(
                &controller,
                "host-local",
                AppRemoteBrowserMode::MultiSelectReference,
                None,
                Some(WORKSPACE),
            )
            .await
            .expect("open with failing read");
            let failed = browser_snapshot(&controller);
            assert_eq!(failed.load_state, expected_state, "{failure:?}");
            assert!(failed.entries.is_empty(), "{failure:?}");
            assert_eq!(
                failed.current_path, WORKSPACE,
                "a failed read must keep the resolved workspace for Retry ({failure:?}): {failed:?}"
            );

            // The read recovers; Retry must re-read the workspace, not $HOME.
            fake.lock().expect("fake").list_errors.clear();
            dispatch_browser(&controller, RemoteBrowserAction::Refresh)
                .await
                .expect("refresh");
            let recovered = browser_snapshot(&controller);
            assert_eq!(recovered.current_path, WORKSPACE, "{failure:?}");
            assert_eq!(recovered.anchor, AppRemoteBrowserAnchor::Workspace);
            assert_eq!(
                entry_names(&recovered),
                vec!["src", "README.md", "photo.png"],
                "{failure:?}"
            );
            assert_eq!(
                recovered.load_state,
                AppRemoteBrowserLoadState::Loaded {
                    truncated_total: None
                }
            );
        }
    }

    // --- debounced search must not outlive a newer browser transition ---

    #[tokio::test(start_paused = true)]
    async fn bp074_navigate_during_debounce_wins_over_stale_search() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        assert_eq!(
            entry_names(&browser_snapshot(&controller)),
            vec!["src", "README.md", "photo.png"]
        );
        let search = dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        );
        let navigate = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            dispatch_browser(
                &controller,
                RemoteBrowserAction::Navigate {
                    path: HOME.to_owned(),
                },
            )
            .await
        };
        let (searched, navigated) = tokio::join!(search, navigate);
        searched.expect("search dispatch");
        navigated.expect("navigate dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(
            after.current_path, HOME,
            "the newer navigation owns current_path: {after:?}"
        );
        assert_eq!(
            after.search_query, "",
            "navigation clears the abandoned query: {after:?}"
        );
        assert_eq!(
            entry_names(&after),
            vec!["whalerein", "Documents", "notes.md"],
            "old-directory search results must not overwrite the newer listing: {after:?}"
        );
        assert!(!entry_names(&after).contains(&"reader.rs"));
        let searches = fake.lock().expect("fake").search_calls();
        assert!(
            searches.is_empty(),
            "the abandoned debounced search must not reach the Host: {searches:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bp074_select_anchor_during_debounce_wins_over_stale_search() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let search = dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        );
        let anchor = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            dispatch_browser(
                &controller,
                RemoteBrowserAction::SelectAnchor {
                    anchor: AppRemoteBrowserAnchor::Home,
                },
            )
            .await
        };
        let (searched, anchored) = tokio::join!(search, anchor);
        searched.expect("search dispatch");
        anchored.expect("anchor dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(after.anchor, AppRemoteBrowserAnchor::Home);
        assert_eq!(after.current_path, HOME);
        assert_eq!(after.search_query, "");
        assert_eq!(
            entry_names(&after),
            vec!["whalerein", "Documents", "notes.md"],
            "an anchor switch must not be repainted by the old workspace search: {after:?}"
        );
        assert!(!entry_names(&after).contains(&"reader.rs"));
        let searches = fake.lock().expect("fake").search_calls();
        assert!(
            searches.is_empty(),
            "the abandoned debounced search must not reach the Host: {searches:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bp074_open_other_host_during_debounce_keeps_new_listing() {
        use crate::api::HostInfo;

        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let scenario =
            crate::app_state::scenario::scenario_by_id("picker.remote-browser-workspace")
                .expect("scenario");
        let mut shell = scenario.shell.clone();
        shell.hosts.push(HostInfo {
            host_id: "host-b".to_owned(),
            display_name: "Host B".to_owned(),
            online: true,
            ..HostInfo::default()
        });
        controller.shared.update(|state| state.shell.apply(shell));
        {
            let mut fake_state = fake.lock().expect("fake remote fs");
            fake_state.directories.insert(
                ("host-b".to_owned(), "/work/b".to_owned()),
                DirectoryPage {
                    canonical_path: "/work/b".to_owned(),
                    home_path: "/home/b".to_owned(),
                    parent_path: Some("/work".to_owned()),
                    entries: vec![RemoteDirEntry {
                        name: "beta.txt".to_owned(),
                        full_path: "/work/b/beta.txt".to_owned(),
                        relative_path: "beta.txt".to_owned(),
                        kind: crate::api::RemoteEntryKind::File,
                        is_hidden: false,
                        size_bytes: 10,
                    }],
                    total_count: 1,
                    truncated: false,
                    next_cursor: None,
                },
            );
            // A search for the old query on the new Host, so a stale search
            // that runs for the new browser would be visibly wrong too.
            fake_state.searches.insert(
                ("host-b".to_owned(), "read".to_owned()),
                WorkspaceSearchPage {
                    canonical_root: "/work/b".to_owned(),
                    entries: vec![RemoteDirEntry {
                        name: "stale-b.txt".to_owned(),
                        full_path: "/work/b/stale-b.txt".to_owned(),
                        relative_path: "stale-b.txt".to_owned(),
                        kind: crate::api::RemoteEntryKind::File,
                        is_hidden: false,
                        size_bytes: 10,
                    }],
                    truncated: false,
                },
            );
        }

        let search = dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        );
        let open = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            open_browser(
                &controller,
                "host-b",
                AppRemoteBrowserMode::MultiSelectReference,
                Some("/work/b"),
                Some("/work/b"),
            )
            .await
        };
        let (searched, opened) = tokio::join!(search, open);
        searched.expect("search dispatch");
        opened.expect("open dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(after.host_id, "host-b");
        assert_eq!(after.current_path, "/work/b");
        assert_eq!(after.search_query, "");
        assert_eq!(
            entry_names(&after),
            vec!["beta.txt"],
            "the old Host's search must not repaint the newly opened browser: {after:?}"
        );
        let searches = fake.lock().expect("fake").search_calls();
        assert!(
            searches.is_empty(),
            "no search RPC may run for the abandoned old-host query: {searches:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bp074_refresh_during_debounce_runs_one_search() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let search = dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        );
        let refresh = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            dispatch_browser(&controller, RemoteBrowserAction::Refresh).await
        };
        let (searched, refreshed) = tokio::join!(search, refresh);
        searched.expect("search dispatch");
        refreshed.expect("refresh dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(after.current_path, WORKSPACE);
        assert_eq!(after.search_query, "read");
        assert_eq!(entry_names(&after), vec!["README.md", "reader.rs"]);
        assert_eq!(
            after.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        let searches = fake.lock().expect("fake").search_calls();
        assert_eq!(
            searches,
            vec![(
                "host-local".to_owned(),
                WORKSPACE.to_owned(),
                "read".to_owned()
            )],
            "Refresh must supersede the pending debounced search instead of issuing a duplicate RPC: {searches:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bp074_create_folder_during_debounce_does_not_apply_stale_search() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let search = dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        );
        let create = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            dispatch_browser(
                &controller,
                RemoteBrowserAction::CreateFolder {
                    name: "new-folder".to_owned(),
                },
            )
            .await
        };
        let (searched, created) = tokio::join!(search, create);
        searched.expect("search dispatch");
        created.expect("create folder dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(after.current_path, WORKSPACE);
        assert!(
            entry_names(&after).contains(&"new-folder"),
            "the refreshed directory carrying the created folder must survive the abandoned search: {after:?}"
        );
        let searches = fake.lock().expect("fake").search_calls();
        assert!(
            searches.is_empty(),
            "CreateFolder must invalidate the pending debounced search: {searches:?}"
        );
        // The folder refresh must also carry the new entry from the Host.
        assert!(
            entry_names(&after).contains(&"src") && entry_names(&after).contains(&"README.md"),
            "{after:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bp074_close_during_debounce_does_not_revive_closed_browser() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let search = dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        );
        let close = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            dispatch_browser(&controller, RemoteBrowserAction::Close).await
        };
        let (searched, closed) = tokio::join!(search, close);
        searched.expect("search dispatch");
        closed.expect("close dispatch");

        let after = browser_snapshot(&controller);
        assert!(after.entries.is_empty(), "{after:?}");
        assert_eq!(after.search_query, "");
        assert_eq!(after.current_path, WORKSPACE);
        assert_eq!(after.load_state, AppRemoteBrowserLoadState::Idle);
        assert!(fake.lock().expect("fake").search_calls().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn bp074_direct_search_and_clear_still_work() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        )
        .await
        .expect("search");
        let searched = browser_snapshot(&controller);
        assert_eq!(searched.current_path, WORKSPACE);
        assert_eq!(searched.search_query, "read");
        assert_eq!(entry_names(&searched), vec!["README.md", "reader.rs"]);
        assert_eq!(
            searched.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert_eq!(
            fake.lock().expect("fake").search_calls(),
            vec![(
                "host-local".to_owned(),
                WORKSPACE.to_owned(),
                "read".to_owned()
            )]
        );

        // Clearing the query restores the directory view.
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: String::new(),
            },
        )
        .await
        .expect("clear search");
        let cleared = browser_snapshot(&controller);
        assert_eq!(cleared.current_path, WORKSPACE);
        assert_eq!(cleared.search_query, "");
        assert_eq!(entry_names(&cleared), vec!["src", "README.md", "photo.png"]);
        assert_eq!(fake.lock().expect("fake").search_calls().len(), 1);
    }

    // --- creating a folder during an active search must not leave the
    // query set while projecting the unfiltered directory ---

    #[tokio::test]
    async fn bp076_create_folder_clears_active_search_and_restores_directory_view() {
        let (controller, _fake) = scripted_browser("picker.remote-browser-workspace");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        )
        .await
        .expect("search");
        let searched = browser_snapshot(&controller);
        assert_eq!(searched.search_query, "read");
        assert_eq!(entry_names(&searched), vec!["README.md", "reader.rs"]);

        dispatch_browser(
            &controller,
            RemoteBrowserAction::CreateFolder {
                name: "new-folder".to_owned(),
            },
        )
        .await
        .expect("create folder");
        let after = browser_snapshot(&controller);
        assert_eq!(
            after.search_query, "",
            "creating a folder must clear the active search so the search field matches the refreshed directory: {after:?}"
        );
        assert_eq!(after.current_path, WORKSPACE);
        assert_eq!(
            entry_names(&after),
            vec!["src", "README.md", "photo.png", "new-folder"],
            "the refreshed directory (including the created folder) must be projected unfiltered: {after:?}"
        );
        assert_eq!(
            after.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert!(!after.has_more);
    }

    #[tokio::test]
    async fn bp076_create_folder_clears_search_and_restores_has_more_on_paginated_directory() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        {
            let mut state = fake.lock().expect("fake remote fs");
            let page = state
                .directories
                .get_mut(&("host-local".to_owned(), WORKSPACE.to_owned()))
                .expect("workspace page");
            page.truncated = true;
            page.total_count = 5;
            page.next_cursor = Some("offset:2".to_owned());
        }
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Search {
                query: "read".to_owned(),
            },
        )
        .await
        .expect("search");
        let searched = browser_snapshot(&controller);
        assert_eq!(searched.search_query, "read");
        assert_eq!(entry_names(&searched), vec!["README.md", "reader.rs"]);
        assert!(
            !searched.has_more,
            "search results never advertise directory pagination: {searched:?}"
        );

        dispatch_browser(
            &controller,
            RemoteBrowserAction::CreateFolder {
                name: "new-paginated".to_owned(),
            },
        )
        .await
        .expect("create folder");
        let after = browser_snapshot(&controller);
        assert_eq!(
            after.search_query, "",
            "the active search must be cleared when the refreshed directory replaces the results: {after:?}"
        );
        assert_eq!(
            after.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: Some(5)
            }
        );
        assert!(
            after.has_more,
            "the directory page still carries a next cursor, so Load More must be offered again: {after:?}"
        );
        assert_eq!(
            entry_names(&after),
            vec!["src", "README.md", "photo.png", "new-paginated"]
        );
    }

    #[tokio::test]
    async fn bp076_create_folder_without_active_search_still_refreshes_directory() {
        let (controller, _fake) = scripted_browser("picker.remote-browser-workspace");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::CreateFolder {
                name: "plain-folder".to_owned(),
            },
        )
        .await
        .expect("create folder");
        let after = browser_snapshot(&controller);
        assert_eq!(after.search_query, "");
        assert_eq!(after.current_path, WORKSPACE);
        assert_eq!(
            entry_names(&after),
            vec!["src", "README.md", "photo.png", "plain-folder"]
        );
    }

    // --- a query typed while a directory read is in flight must not
    // be wiped by that older directory response ---

    #[tokio::test(start_paused = true)]
    async fn bp103_typed_search_survives_a_navigate_directory_read_within_the_debounce() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let gate = Arc::new(FakeGate::new());
        fake.lock().expect("fake").list_gate = Some(Arc::clone(&gate));
        let navigate = dispatch_browser(
            &controller,
            RemoteBrowserAction::Navigate {
                path: HOME.to_owned(),
            },
        );
        let typed = async {
            gate.wait_entered().await;
            let search = dispatch_browser(
                &controller,
                RemoteBrowserAction::Search {
                    query: "read".to_owned(),
                },
            );
            let release = async {
                // The directory response lands inside the 120 ms debounce.
                tokio::time::sleep(Duration::from_millis(20)).await;
                gate.open();
            };
            let (searched, ()) = tokio::join!(search, release);
            searched
        };
        let (navigated, searched) = tokio::join!(navigate, typed);
        navigated.expect("navigate dispatch");
        searched.expect("search dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(
            after.search_query, "read",
            "typing while the directory read was pending must keep the query: {after:?}"
        );
        assert_eq!(
            entry_names(&after),
            vec!["README.md", "reader.rs"],
            "the debounced search must run and project its results: {after:?}"
        );
        assert_eq!(after.current_path, HOME);
        assert_eq!(
            after.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert_eq!(
            fake.lock().expect("fake").search_calls(),
            vec![("host-local".to_owned(), HOME.to_owned(), "read".to_owned())],
            "the search typed during the pending read must reach the Host"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn bp103_typed_search_survives_a_refresh_directory_read_within_the_debounce() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let gate = Arc::new(FakeGate::new());
        fake.lock().expect("fake").list_gate = Some(Arc::clone(&gate));
        let refresh = dispatch_browser(&controller, RemoteBrowserAction::Refresh);
        let typed = async {
            gate.wait_entered().await;
            let search = dispatch_browser(
                &controller,
                RemoteBrowserAction::Search {
                    query: "read".to_owned(),
                },
            );
            let release = async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                gate.open();
            };
            let (searched, ()) = tokio::join!(search, release);
            searched
        };
        let (refreshed, searched) = tokio::join!(refresh, typed);
        refreshed.expect("refresh dispatch");
        searched.expect("search dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(
            after.search_query, "read",
            "the pending refresh's old directory response must not clear the typed query: {after:?}"
        );
        assert_eq!(entry_names(&after), vec!["README.md", "reader.rs"]);
        assert_eq!(
            after.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert_eq!(
            fake.lock().expect("fake").search_calls(),
            vec![(
                "host-local".to_owned(),
                WORKSPACE.to_owned(),
                "read".to_owned()
            )]
        );
    }

    // --- Refresh captures its context before the capability probe;
    // a query typed during the probe must not be overwritten by the refresh ---

    #[tokio::test(start_paused = true)]
    async fn bp107_search_typed_during_the_refresh_probe_wins_over_the_refresh() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        let gate = Arc::new(FakeGate::new());
        fake.lock().expect("fake").probe_gate = Some(Arc::clone(&gate));
        let refresh = dispatch_browser(&controller, RemoteBrowserAction::Refresh);
        let typed = async {
            gate.wait_entered().await;
            let search = dispatch_browser(
                &controller,
                RemoteBrowserAction::Search {
                    query: "read".to_owned(),
                },
            );
            let release = async {
                // The capability probe resolves inside the 120 ms debounce.
                tokio::time::sleep(Duration::from_millis(20)).await;
                gate.open();
            };
            let (searched, ()) = tokio::join!(search, release);
            searched
        };
        let (refreshed, searched) = tokio::join!(refresh, typed);
        refreshed.expect("refresh dispatch");
        searched.expect("search dispatch");

        let after = browser_snapshot(&controller);
        assert_eq!(
            after.search_query, "read",
            "the query typed during the probe must survive the stale refresh: {after:?}"
        );
        assert_eq!(
            after.current_path, WORKSPACE,
            "the refresh's captured old directory must not replace the newer search target: {after:?}"
        );
        assert_eq!(
            entry_names(&after),
            vec!["README.md", "reader.rs"],
            "the newer search must own the projected results: {after:?}"
        );
        assert_eq!(
            after.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        let state = fake.lock().expect("fake");
        assert_eq!(
            state.search_calls(),
            vec![(
                "host-local".to_owned(),
                WORKSPACE.to_owned(),
                "read".to_owned()
            )],
            "exactly the newer search reaches the Host"
        );
        assert!(
            !state
                .calls
                .iter()
                .any(|call| matches!(call, FakeFsCall::ListDirectory { .. })),
            "the superseded refresh must not start a directory read over the newer search: {:?}",
            state.calls
        );
    }

    // --- a transient capability-probe failure is not "unsupported" ---

    #[tokio::test]
    async fn bp077_probe_failure_on_refresh_projects_typed_state_and_recovers() {
        for (failure, expected_state) in [
            (
                FakeFsError::Timeout,
                AppRemoteBrowserLoadState::Failed {
                    message: "timeout".to_owned(),
                },
            ),
            (FakeFsError::HostOffline, offline("host_offline")),
            (FakeFsError::Unavailable, offline("unavailable")),
            (
                FakeFsError::Unauthorized,
                AppRemoteBrowserLoadState::PermissionDenied {
                    message: "unauthorized".to_owned(),
                },
            ),
            (
                FakeFsError::NotFound,
                AppRemoteBrowserLoadState::Failed {
                    message: "not_found".to_owned(),
                },
            ),
        ] {
            let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
            let before = browser_snapshot(&controller);
            assert_eq!(entry_names(&before), vec!["src", "README.md", "photo.png"]);
            fake.lock().expect("fake").probe_errors.push_back(failure);
            dispatch_browser(&controller, RemoteBrowserAction::Refresh)
                .await
                .expect("refresh");
            let failed = browser_snapshot(&controller);
            assert_eq!(
                failed.load_state, expected_state,
                "a {failure:?} capability probe must project its typed state, not unsupported: {failed:?}"
            );
            assert_ne!(
                failed.load_state,
                unsupported(),
                "{failure:?} must not be collapsed to unsupported"
            );
            assert!(
                failed.entries.is_empty(),
                "consistent with a directory refresh failure, the unverified listing is cleared: {failed:?}"
            );
            assert_eq!(failed.current_path, WORKSPACE);

            // Retry once the probe answers again; the workspace listing returns.
            dispatch_browser(&controller, RemoteBrowserAction::Refresh)
                .await
                .expect("retry refresh");
            let recovered = browser_snapshot(&controller);
            assert_eq!(
                recovered.load_state,
                AppRemoteBrowserLoadState::Loaded {
                    truncated_total: None
                },
                "{failure:?}"
            );
            assert_eq!(
                entry_names(&recovered),
                vec!["src", "README.md", "photo.png"],
                "{failure:?}"
            );
            assert_eq!(recovered.anchor, AppRemoteBrowserAnchor::Workspace);
        }
    }

    #[tokio::test]
    async fn bp077_probe_failure_on_open_projects_typed_state_and_recovers() {
        for (failure, expected_state) in [
            (
                FakeFsError::Timeout,
                AppRemoteBrowserLoadState::Failed {
                    message: "timeout".to_owned(),
                },
            ),
            (FakeFsError::HostOffline, offline("host_offline")),
            (FakeFsError::Unavailable, offline("unavailable")),
        ] {
            let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
            dispatch_browser(&controller, RemoteBrowserAction::Close)
                .await
                .expect("close");
            fake.lock().expect("fake").probe_errors.push_back(failure);
            open_browser(
                &controller,
                "host-local",
                AppRemoteBrowserMode::MultiSelectReference,
                None,
                Some(WORKSPACE),
            )
            .await
            .expect("open with failing probe");
            let opened = browser_snapshot(&controller);
            assert_eq!(
                opened.load_state, expected_state,
                "an open-time {failure:?} capability probe must project its typed state, not unsupported: {opened:?}"
            );
            assert_ne!(opened.load_state, unsupported(), "{failure:?}");
            assert!(opened.entries.is_empty(), "{failure:?}");
            assert_eq!(opened.current_path, WORKSPACE, "{failure:?}");

            dispatch_browser(&controller, RemoteBrowserAction::Refresh)
                .await
                .expect("retry refresh");
            let recovered = browser_snapshot(&controller);
            assert_eq!(
                recovered.load_state,
                AppRemoteBrowserLoadState::Loaded {
                    truncated_total: None
                },
                "{failure:?}"
            );
            assert_eq!(
                entry_names(&recovered),
                vec!["src", "README.md", "photo.png"],
                "{failure:?}"
            );
            assert_eq!(recovered.anchor, AppRemoteBrowserAnchor::Workspace);
        }
    }

    #[tokio::test]
    async fn bp077_unsupported_and_protocol_probe_errors_still_project_unsupported() {
        for failure in [FakeFsError::Unsupported, FakeFsError::ProtocolIncompatible] {
            // Refresh path after a verified listing.
            let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
            fake.lock().expect("fake").probe_errors.push_back(failure);
            dispatch_browser(&controller, RemoteBrowserAction::Refresh)
                .await
                .expect("refresh");
            let failed = browser_snapshot(&controller);
            assert_eq!(
                failed.load_state,
                unsupported(),
                "{failure:?} on refresh means browsing is unsupported"
            );
            assert!(failed.entries.is_empty(), "{failure:?}");

            // Open path.
            let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
            dispatch_browser(&controller, RemoteBrowserAction::Close)
                .await
                .expect("close");
            fake.lock().expect("fake").probe_errors.push_back(failure);
            open_browser(
                &controller,
                "host-local",
                AppRemoteBrowserMode::MultiSelectReference,
                None,
                Some(WORKSPACE),
            )
            .await
            .expect("open");
            let opened = browser_snapshot(&controller);
            assert_eq!(
                opened.load_state,
                unsupported(),
                "{failure:?} on open means browsing is unsupported"
            );
            assert!(opened.entries.is_empty(), "{failure:?}");
        }
    }

    #[tokio::test]
    async fn bp077_probe_success_without_browse_still_projects_unsupported_and_recovers() {
        let (controller, fake) = scripted_browser("picker.remote-browser-workspace");
        fake.lock().expect("fake").capabilities.browse = false;
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close");
        open_browser(
            &controller,
            "host-local",
            AppRemoteBrowserMode::MultiSelectReference,
            None,
            Some(WORKSPACE),
        )
        .await
        .expect("open");
        let opened = browser_snapshot(&controller);
        assert_eq!(
            opened.load_state,
            unsupported(),
            "a Host that answered browse=false is unsupported: {opened:?}"
        );
        assert!(opened.entries.is_empty());

        // Once the Host advertises browsing again, Retry re-probes and loads.
        fake.lock().expect("fake").capabilities.browse = true;
        dispatch_browser(&controller, RemoteBrowserAction::Refresh)
            .await
            .expect("refresh");
        let recovered = browser_snapshot(&controller);
        assert_eq!(
            recovered.load_state,
            AppRemoteBrowserLoadState::Loaded {
                truncated_total: None
            }
        );
        assert_eq!(
            entry_names(&recovered),
            vec!["src", "README.md", "photo.png"]
        );
        assert_eq!(recovered.anchor, AppRemoteBrowserAnchor::Workspace);
    }

    // --- ApplySelection on a closed page must not clear draft refs ---

    const README: &str = "/Users/me/whalerein/README.md";
    const SRC: &str = "/Users/me/whalerein/src";

    #[tokio::test]
    async fn bp157_duplicate_apply_after_close_preserves_applied_remote_refs() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("first apply");
        assert_eq!(draft_remote_paths(&controller), vec![README.to_owned()]);
        assert!(!browser_is_open(&controller));
        let closed = browser_snapshot(&controller);

        // The page is already closed: a duplicate/late confirmation (double
        // tap or a direct Core/FFI caller) must not be read as "unchecked all".
        let result = dispatch_browser(&controller, RemoteBrowserAction::ApplySelection).await;
        assert_eq!(
            draft_remote_paths(&controller),
            vec![README.to_owned()],
            "a closed-page ApplySelection must leave the applied remote refs intact: {result:?}"
        );
        assert_eq!(
            result
                .expect_err("closed-page ApplySelection must be rejected")
                .code,
            ErrorCode::NotOpen
        );
        assert_eq!(browser_snapshot(&controller), closed);
    }

    #[tokio::test]
    async fn bp157_closed_after_close_action_preserves_existing_draft_remote_refs() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("seed draft remote refs");
        assert_eq!(draft_remote_paths(&controller), vec![README.to_owned()]);

        // Reopen the picker over the existing draft with a selection, then
        // dismiss it without confirming.
        open_browser(
            &controller,
            "host-local",
            AppRemoteBrowserMode::MultiSelectReference,
            None,
            Some(WORKSPACE),
        )
        .await
        .expect("reopen");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::ToggleSelect {
                path: SRC.to_owned(),
            },
        )
        .await
        .expect("toggle");
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("dismiss picker");
        let closed = browser_snapshot(&controller);
        assert_eq!(closed.selected_paths, vec![SRC.to_owned()]);

        let result = dispatch_browser(&controller, RemoteBrowserAction::ApplySelection).await;
        assert_eq!(
            draft_remote_paths(&controller),
            vec![README.to_owned()],
            "applying a page dismissed without confirmation must not clear draft refs: {result:?}"
        );
        assert_eq!(
            result
                .expect_err("closed-page ApplySelection must be rejected")
                .code,
            ErrorCode::NotOpen
        );
        assert_eq!(browser_snapshot(&controller), closed);
    }

    #[tokio::test]
    async fn bp157_open_multi_select_empty_apply_still_clears_draft_remote_refs() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("seed draft remote refs");
        assert_eq!(draft_remote_paths(&controller), vec![README.to_owned()]);

        // Reopen with nothing selected: this is the legitimate "uncheck all,
        // then confirm" empty apply that `allowEmptyConfirm` exposes.
        open_browser(
            &controller,
            "host-local",
            AppRemoteBrowserMode::MultiSelectReference,
            None,
            Some(WORKSPACE),
        )
        .await
        .expect("reopen");
        let opened = browser_snapshot(&controller);
        assert!(browser_is_open(&controller), "{opened:?}");
        assert!(opened.selected_paths.is_empty(), "{opened:?}");
        assert_eq!(draft_remote_paths(&controller), vec![README.to_owned()]);

        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("open empty apply");
        assert!(
            draft_remote_paths(&controller).is_empty(),
            "an open multi-select page with an empty selection remains authoritative"
        );
        assert!(!browser_is_open(&controller));
        assert!(browser_snapshot(&controller).selected_paths.is_empty());
    }

    #[tokio::test]
    async fn bp157_open_multi_select_apply_replaces_draft_refs_with_selection() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::ToggleSelect {
                path: SRC.to_owned(),
            },
        )
        .await
        .expect("toggle");
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("open apply");
        assert_eq!(
            draft_remote_paths(&controller),
            vec![README.to_owned(), SRC.to_owned()]
        );
        assert!(!browser_is_open(&controller));
        assert_eq!(
            browser_snapshot(&controller).selected_paths,
            vec![README.to_owned(), SRC.to_owned()]
        );
    }

    #[tokio::test]
    async fn bp157_closed_single_directory_apply_is_rejected_without_changing_the_pick() {
        let controller =
            AppController::for_scenario("picker.remote-browser-offline").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("open single-directory apply");
        let applied = browser_snapshot(&controller);
        assert_eq!(applied.selected_paths, vec![WORKSPACE.to_owned()]);
        assert_eq!(applied.current_path, WORKSPACE);
        assert!(!browser_is_open(&controller));

        let result = dispatch_browser(&controller, RemoteBrowserAction::ApplySelection).await;
        assert_eq!(
            result
                .expect_err("closed single-directory apply must be rejected")
                .code,
            ErrorCode::NotOpen
        );
        assert_eq!(
            browser_snapshot(&controller),
            applied,
            "a closed single-directory apply must not re-project or reset the chosen directory"
        );
        assert!(!browser_is_open(&controller));
        assert!(draft_remote_paths(&controller).is_empty());
    }

    #[tokio::test]
    async fn bp157_multi_select_apply_rejects_a_mismatched_browser_host() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close seeded picker");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Open {
                host_id: "host-remote".to_owned(),
                mode: AppRemoteBrowserMode::MultiSelectReference,
                initial_path: None,
                workspace_path: None,
                initial_selected_paths: vec!["/remote/report.md".to_owned()],
            },
        )
        .await
        .expect("open foreign host");
        let opened = browser_snapshot(&controller);
        assert_eq!(opened.host_id, "host-remote");
        assert_eq!(opened.selected_paths, vec!["/remote/report.md".to_owned()]);
        assert!(browser_is_open(&controller));

        let result = dispatch_browser(&controller, RemoteBrowserAction::ApplySelection).await;
        assert!(
            draft_remote_paths(&controller).is_empty(),
            "a selection from another Host must not enter the host-local conversation draft: {result:?}"
        );
        assert_eq!(
            result
                .expect_err("a foreign-host picker must not apply to this conversation")
                .code,
            ErrorCode::NotOpen
        );
        assert_eq!(
            browser_snapshot(&controller),
            opened,
            "a rejected host mismatch must leave the picker page and its selection intact"
        );
    }

    #[tokio::test]
    async fn bp157_multi_select_apply_rejects_a_mismatched_conversation_session() {
        let controller = AppController::for_scenario("activity.multi-session").expect("controller");
        let origin = SessionRef::new("host-local", "session-activity");
        let other = SessionRef::new("host-local", "session-activity-other");
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Open {
                host_id: "host-local".to_owned(),
                mode: AppRemoteBrowserMode::MultiSelectReference,
                initial_path: None,
                workspace_path: Some("/work/whalerein".to_owned()),
                initial_selected_paths: vec!["/work/whalerein/README.md".to_owned()],
            },
        )
        .await
        .expect("open picker for origin session");
        let opened = browser_snapshot(&controller);
        assert_eq!(opened.host_id, "host-local");
        assert_eq!(
            opened.selected_paths,
            vec!["/work/whalerein/README.md".to_owned()]
        );
        assert!(browser_is_open(&controller));

        controller
            .dispatch(AppAction::OpenConversation {
                session: other.clone(),
            })
            .await
            .expect("switch to the other session");
        let result = dispatch_browser(&controller, RemoteBrowserAction::ApplySelection).await;
        assert_eq!(
            result
                .expect_err("a picker opened for another session must not apply here")
                .code,
            ErrorCode::NotOpen
        );
        assert!(
            draft_remote_paths(&controller).is_empty(),
            "the other session's draft must stay untouched"
        );
        assert!(
            browser_is_open(&controller),
            "a rejected session mismatch must leave the picker page open"
        );
        assert_eq!(
            browser_snapshot(&controller),
            opened,
            "the picker page and its selection must stay intact after a rejected session mismatch"
        );

        // Returning to the session that opened the picker still applies its
        // selection without re-opening the page.
        controller
            .dispatch(AppAction::OpenConversation {
                session: origin.clone(),
            })
            .await
            .expect("switch back to the origin session");
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("apply for the origin session");
        assert_eq!(
            draft_remote_paths(&controller),
            vec!["/work/whalerein/README.md".to_owned()]
        );
        assert!(!browser_is_open(&controller));
    }

    #[tokio::test]
    async fn bp157_multi_select_apply_without_an_open_conversation_keeps_the_picker_page() {
        let controller =
            AppController::for_scenario("picker.remote-browser-workspace").expect("controller");
        let opened = browser_snapshot(&controller);
        assert_eq!(opened.selected_paths, vec![README.to_owned()]);
        controller
            .dispatch(AppAction::CloseConversation)
            .await
            .expect("close conversation");

        let result = dispatch_browser(&controller, RemoteBrowserAction::ApplySelection).await;
        assert_eq!(
            result
                .expect_err("there is no open conversation to receive the selection")
                .code,
            ErrorCode::NotOpen
        );
        assert!(
            browser_is_open(&controller),
            "a rejected apply must not consume the open picker page"
        );
        assert_eq!(
            browser_snapshot(&controller),
            opened,
            "the open picker page and its selection must stay intact after a rejected apply"
        );

        // Once the conversation is open again the same page still applies.
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-picker"),
            })
            .await
            .expect("reopen conversation");
        dispatch_browser(&controller, RemoteBrowserAction::ApplySelection)
            .await
            .expect("apply after reopen");
        assert_eq!(draft_remote_paths(&controller), vec![README.to_owned()]);
        assert!(!browser_is_open(&controller));
    }

    #[tokio::test]
    async fn bug84_open_remote_browser_fenced_against_close_while_probing() {
        let (controller, fs) = scripted_browser("picker.remote-browser-workspace");
        let controller = Arc::new(controller);
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close initial");
        assert!(!browser_is_open(&controller));

        let gate = Arc::new(FakeGate::new());
        fs.lock().expect("fs").probe_gate = Some(Arc::clone(&gate));

        let open_task = {
            let controller = Arc::clone(&controller);
            tokio::spawn(async move {
                dispatch_browser(
                    &controller,
                    RemoteBrowserAction::Open {
                        host_id: "host-local".to_owned(),
                        mode: AppRemoteBrowserMode::SingleDirectory,
                        initial_path: Some("/work/whalerein".to_owned()),
                        workspace_path: Some("/work/whalerein".to_owned()),
                        initial_selected_paths: Vec::new(),
                    },
                )
                .await
            })
        };

        gate.wait_entered().await;
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close while probing");
        gate.open();
        open_task.await.expect("join open").expect("open ok");

        assert!(
            !browser_is_open(&controller),
            "stale Open completing after Close must not resurrect the remote browser"
        );
    }

    #[tokio::test]
    async fn bug84_open_remote_browser_fenced_against_newer_open_while_probing() {
        let (controller, fs) = scripted_browser("picker.remote-browser-workspace");
        let controller = Arc::new(controller);
        // Seed a second online host `host-b` in shell and scripted remote fs.
        controller.shared.update(|state| {
            let mut shell = crate::app_state::backend::ShellStatus {
                paired: true,
                signed_in: true,
                default_host: Some("host-local".to_owned()),
                hosts: vec![
                    crate::api::HostInfo {
                        host_id: "host-local".to_owned(),
                        display_name: "Host Local".to_owned(),
                        online: true,
                        ..Default::default()
                    },
                    crate::api::HostInfo {
                        host_id: "host-b".to_owned(),
                        display_name: "Host B".to_owned(),
                        online: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            };
            shell.connections.push(crate::api::ConnectionSnapshot {
                host_id: "host-local".to_owned(),
                state: crate::api::ConnectionState::Connected,
                code: None,
                since_unix_ms: 1,
            });
            shell.connections.push(crate::api::ConnectionSnapshot {
                host_id: "host-b".to_owned(),
                state: crate::api::ConnectionState::Connected,
                code: None,
                since_unix_ms: 1,
            });
            state.shell.apply(shell);
        });
        fs.lock().expect("fs").directories.insert(
            ("host-b".to_owned(), "/b".to_owned()),
            DirectoryPage {
                canonical_path: "/b".to_owned(),
                parent_path: Some("/".to_owned()),
                home_path: "/".to_owned(),
                entries: Vec::new(),
                next_cursor: None,
                truncated: false,
                total_count: 0,
            },
        );
        dispatch_browser(&controller, RemoteBrowserAction::Close)
            .await
            .expect("close initial");

        let gate = Arc::new(FakeGate::new());
        fs.lock().expect("fs").probe_gate = Some(Arc::clone(&gate));

        let stale_open = {
            let controller = Arc::clone(&controller);
            tokio::spawn(async move {
                dispatch_browser(
                    &controller,
                    RemoteBrowserAction::Open {
                        host_id: "host-local".to_owned(),
                        mode: AppRemoteBrowserMode::SingleDirectory,
                        initial_path: Some("/work/whalerein".to_owned()),
                        workspace_path: Some("/work/whalerein".to_owned()),
                        initial_selected_paths: Vec::new(),
                    },
                )
                .await
            })
        };

        gate.wait_entered().await;
        // Newer Open for host-b completes while host-local probe is gated.
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Open {
                host_id: "host-b".to_owned(),
                mode: AppRemoteBrowserMode::SingleDirectory,
                initial_path: Some("/b".to_owned()),
                workspace_path: Some("/b".to_owned()),
                initial_selected_paths: Vec::new(),
            },
        )
        .await
        .expect("open host-b");
        assert_eq!(browser_snapshot(&controller).host_id, "host-b");

        gate.open();
        stale_open.await.expect("join stale open").expect("open ok");

        let settled = browser_snapshot(&controller);
        assert!(browser_is_open(&controller));
        assert_eq!(
            settled.host_id, "host-b",
            "stale Open(host-local) must not overwrite newer Open(host-b)"
        );
        assert_eq!(settled.current_path, "/b");
    }

    #[tokio::test]
    async fn bug85_create_folder_completing_after_navigate_does_not_overwrite_new_directory() {
        let (controller, fs) = scripted_browser("picker.remote-browser-workspace");
        let controller = Arc::new(controller);
        {
            let mut guard = fs.lock().expect("fs");
            guard.directories.insert(
                ("host-local".to_owned(), "/dir-a".to_owned()),
                DirectoryPage {
                    canonical_path: "/dir-a".to_owned(),
                    parent_path: Some("/".to_owned()),
                    home_path: "/".to_owned(),
                    entries: Vec::new(),
                    next_cursor: None,
                    truncated: false,
                    total_count: 0,
                },
            );
            guard.directories.insert(
                ("host-local".to_owned(), "/dir-b".to_owned()),
                DirectoryPage {
                    canonical_path: "/dir-b".to_owned(),
                    parent_path: Some("/".to_owned()),
                    home_path: "/".to_owned(),
                    entries: vec![RemoteDirEntry {
                        name: "b-only.txt".to_owned(),
                        full_path: "/dir-b/b-only.txt".to_owned(),
                        relative_path: "b-only.txt".to_owned(),
                        kind: crate::api::RemoteEntryKind::File,
                        is_hidden: false,
                        size_bytes: 10,
                    }],
                    next_cursor: None,
                    truncated: false,
                    total_count: 1,
                },
            );
        }

        dispatch_browser(
            &controller,
            RemoteBrowserAction::Open {
                host_id: "host-local".to_owned(),
                mode: AppRemoteBrowserMode::SingleDirectory,
                initial_path: Some("/dir-a".to_owned()),
                workspace_path: Some("/dir-a".to_owned()),
                initial_selected_paths: Vec::new(),
            },
        )
        .await
        .expect("open /dir-a");
        assert_eq!(browser_snapshot(&controller).current_path, "/dir-a");

        let gate = Arc::new(FakeGate::new());
        fs.lock().expect("fs").create_dir_gate = Some(Arc::clone(&gate));

        let create_task = {
            let controller = Arc::clone(&controller);
            tokio::spawn(async move {
                dispatch_browser(
                    &controller,
                    RemoteBrowserAction::CreateFolder {
                        name: "sub".to_owned(),
                    },
                )
                .await
            })
        };

        gate.wait_entered().await;
        dispatch_browser(
            &controller,
            RemoteBrowserAction::Navigate {
                path: "/dir-b".to_owned(),
            },
        )
        .await
        .expect("navigate to /dir-b");
        assert_eq!(browser_snapshot(&controller).current_path, "/dir-b");

        let dir_a_lists_before = fs
            .lock()
            .expect("fs")
            .calls
            .iter()
            .filter(
                |call| matches!(call, FakeFsCall::ListDirectory { path, .. } if path == "/dir-a"),
            )
            .count();

        gate.open();
        create_task.await.expect("join create").expect("create ok");

        let settled = browser_snapshot(&controller);
        assert_eq!(
            settled.current_path, "/dir-b",
            "late CreateFolder completion must not overwrite navigated /dir-b"
        );
        assert_eq!(
            settled
                .entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            vec!["b-only.txt"],
            "entries from /dir-a must not overwrite /dir-b"
        );
        let dir_a_lists_after = fs
            .lock()
            .expect("fs")
            .calls
            .iter()
            .filter(
                |call| matches!(call, FakeFsCall::ListDirectory { path, .. } if path == "/dir-a"),
            )
            .count();
        assert_eq!(
            dir_a_lists_after, dir_a_lists_before,
            "late CreateFolder completion must not re-fetch /dir-a into /dir-b"
        );
    }
}
