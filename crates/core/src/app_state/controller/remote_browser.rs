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
            self.shared.update(|state| {
                state
                    .remote_browser
                    .set_load_state(AppRemoteBrowserLoadState::Offline {
                        message: ErrorCode::HostOffline.as_str().to_owned(),
                    });
            });
            return Ok(());
        }
        let capabilities = self.remote_fs_capabilities(&host_id).await;
        self.shared.update(|state| {
            state
                .remote_browser
                .update_capabilities(capabilities.browse, capabilities.mkdir);
        });
        if !capabilities.browse {
            self.shared.update(|state| {
                state
                    .remote_browser
                    .set_load_state(AppRemoteBrowserLoadState::Failed {
                        message: ErrorCode::Unsupported.as_str().to_owned(),
                    });
            });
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
            self.shared.update(|state| {
                state
                    .remote_browser
                    .set_load_state(AppRemoteBrowserLoadState::Offline {
                        message: ErrorCode::HostOffline.as_str().to_owned(),
                    });
            });
            return Ok(());
        }
        if !capabilities.browse {
            self.shared.update(|state| {
                state
                    .remote_browser
                    .set_load_state(AppRemoteBrowserLoadState::Failed {
                        message: ErrorCode::Unsupported.as_str().to_owned(),
                    });
            });
            return Ok(());
        }
        self.read_remote_directory(host_id, &path, false).await;
        Ok(())
    }

    pub(super) async fn remote_browser_navigate(&self, path: &str) -> AppResult<()> {
        let Some((host_id, can_browse)) = self.shared.update(|state| {
            state.remote_browser.navigate(path).then(|| {
                (
                    state.remote_browser.host_id().to_owned(),
                    state.remote_browser.can_browse(),
                )
            })
        }) else {
            return Err(AppError::new(ErrorCode::NotOpen));
        };
        if !can_browse || !self.host_is_online(&host_id) {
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
            let open = state.remote_browser.is_open();
            let target = state
                .remote_browser
                .select_anchor(anchor)
                .map(|target| (state.remote_browser.host_id().to_owned(), target));
            (open, target)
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
