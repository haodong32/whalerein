//! Remote Host filesystem browser handlers (Phase 2 Loop 1).
//!
//! Capability probe, directory read, workspace search, directory creation and
//! selection application live here; the store only applies fenced transitions.

use super::*;
use crate::app_state::backend::RemoteFsCapabilities;
use crate::app_state::snapshot::{
    AppRemoteBrowserFilter, AppRemoteBrowserLoadState, AppRemoteBrowserMode,
};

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

    /// Project the typed unsupported state when the Host does not advertise
    /// remote browsing, instead of leaving a cleared listing marked loaded.
    fn project_remote_browser_unsupported(&self) {
        self.shared.update(|state| {
            state
                .remote_browser
                .project_unavailable(remote_browser_unsupported_state());
        });
    }

    /// Read the optional remote filesystem capabilities of one Host.
    async fn remote_fs_capabilities(&self, host_id: &str) -> RemoteFsCapabilities {
        self.shared
            .backend
            .remote_fs_capabilities(host_id)
            .await
            .unwrap_or_default()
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

    pub(super) async fn remote_browser_refresh(&self) -> AppResult<()> {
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
            )
        };
        let (host_id, path, workspace, query) = context;
        if !self.host_is_online(&host_id) {
            self.project_remote_browser_offline();
            return Ok(());
        }
        let capabilities = self.remote_fs_capabilities(&host_id).await;
        self.shared.update(|state| {
            state
                .remote_browser
                .update_capabilities(capabilities.browse, capabilities.mkdir);
        });
        if !capabilities.browse {
            self.project_remote_browser_unsupported();
            return Ok(());
        }
        if query.is_empty() {
            self.read_remote_directory(&host_id, &path, true).await;
        } else {
            let root = if path.is_empty() {
                workspace.unwrap_or_default()
            } else {
                path
            };
            self.read_remote_search(&host_id, &root, &query).await;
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
        let host_name = self.host_display_name(host_id);
        let online = self.host_is_online(host_id);
        let capabilities = if online {
            self.remote_fs_capabilities(host_id).await
        } else {
            RemoteFsCapabilities::default()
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
        self.shared.update(|state| {
            state.remote_browser.open(
                host_id,
                &host_name,
                mode,
                resolved_workspace,
                initial_path,
                initial_selected_paths,
                seeded_recent_paths,
                capabilities.browse,
                capabilities.mkdir,
            );
        });
        if !online {
            self.project_remote_browser_offline();
            return Ok(());
        }
        if !capabilities.browse {
            self.project_remote_browser_unsupported();
            return Ok(());
        }
        self.read_remote_directory(host_id, &path, false).await;
        Ok(())
    }

    pub(super) async fn remote_browser_navigate(&self, path: &str) -> AppResult<()> {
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
        self.read_remote_directory(&host_id, &parent, true).await;
        Ok(())
    }

    /// Apply the picker value and close the page.
    pub(super) fn remote_browser_apply_selection(&self) -> AppResult<()> {
        let (mode, refs) = self.shared.update(|state| {
            let mode = state.remote_browser.snapshot().mode;
            (mode, state.remote_browser.apply_selection())
        });
        if mode == AppRemoteBrowserMode::MultiSelectReference {
            let (session, generation) = self.session_scope()?;
            self.shared
                .update_conversation(generation, &session, |conv| {
                    conv.apply_remote_browser_refs(refs);
                });
        }
        Ok(())
    }

    pub(super) fn close_remote_browser(&self) -> AppResult<()> {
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
}
