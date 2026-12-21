//! Model catalog, model selection, session details, create and fork intents.

use super::*;

impl AppController {
    pub(super) async fn load_model_catalog(&self) -> AppResult<()> {
        let session = self.session()?;
        let Some((token, catalog_generation, model_generation)) = self.shared.mutate_mut(|state| {
            if !state.session_management.is_active_session(&session) {
                return None;
            }
            let token = state.identity_scope();
            let catalog_generation = state.session_management.begin_catalog();
            let model_generation = state.session_management.prepare_session_model_read();
            Some((token, catalog_generation, model_generation))
        }) else {
            return Ok(());
        };
        let key = session.key();
        let agent_id = {
            let state = self.shared.state.lock().expect("app state");
            state
                .session_management
                .agent_id_for(&session.host_id, &session.session_id)
        };
        match self.shared.backend.load_model_catalog(&key).await {
            Ok(catalog) => {
                if let Some(agent_id) = agent_id.as_deref() {
                    let _ = self
                        .shared
                        .backend
                        .save_model_catalog(&session.host_id, agent_id, &catalog)
                        .await;
                }
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .apply_catalog(catalog_generation, catalog)
                });
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_catalog(catalog_generation, error.clone())
                });
                return Err(error);
            }
        }
        if let Ok(model) = self.shared.backend.read_session_model(&key).await {
            self.shared.commit(&token, |state| {
                state
                    .session_management
                    .apply_session_model(model_generation, model)
            });
        }
        Ok(())
    }

    pub(super) async fn read_session_model(&self) -> AppResult<()> {
        let session = self.session()?;
        self.load_session_model(&session).await
    }

    pub(super) async fn load_session_model(&self, session: &SessionRef) -> AppResult<()> {
        let (token, generation, active, hydrate_agent) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            let active = state.session_management.is_active_session(session);
            let generation = if active {
                state.session_management.begin_session_model()
            } else {
                state
                    .session_management
                    .begin_inspection_session_model(session)
            };
            let hydrate_agent = if state
                .session_management
                .has_catalog_for(&session.host_id, &session.session_id)
            {
                None
            } else {
                state
                    .session_management
                    .agent_id_for(&session.host_id, &session.session_id)
            };
            (token, generation, active, hydrate_agent)
        });
        if let Some(agent_id) = hydrate_agent {
            if let Ok(Some(cached)) = self
                .shared
                .backend
                .cached_model_catalog(&session.host_id, &agent_id)
                .await
            {
                self.shared.commit(&token, |state| {
                    state.session_management.seed_agent_catalog(
                        &session.host_id,
                        &agent_id,
                        cached,
                    );
                });
            }
        }
        match self.shared.backend.read_session_model(&session.key()).await {
            Ok(model) => {
                self.shared.commit(&token, |state| {
                    if active {
                        state
                            .session_management
                            .apply_session_model(generation, model)
                    } else {
                        state
                            .session_management
                            .apply_inspection_session_model(generation, model)
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    if active {
                        state
                            .session_management
                            .fail_session_model(generation, error.clone())
                    } else {
                        state
                            .session_management
                            .fail_inspection_session_model(generation, error.clone())
                    }
                });
                Err(error)
            }
        }
    }

    pub(super) async fn load_session_details(&self, session: &SessionRef) -> AppResult<()> {
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            (token, state.session_management.begin_details(session))
        });
        match self
            .shared
            .backend
            .load_session_details(&session.key())
            .await
        {
            Ok(summary) => {
                let detail = AppSessionDetail::from_summary(&session.host_id, summary);
                self.shared.commit(&token, |state| {
                    state.session_management.apply_details(generation, detail)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_details(generation, error.clone())
                });
                Err(error)
            }
        }
    }

    pub(super) async fn load_session_agents(&self, host_id: &str) -> AppResult<()> {
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            (token, state.session_management.begin_agents(host_id))
        });
        match self.shared.backend.load_session_agents(host_id).await {
            Ok(agents) => {
                let agents = agents.into_iter().map(Into::into).collect();
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .apply_agents(generation, host_id, agents)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_agents(generation, host_id, error.clone())
                });
                Err(error)
            }
        }
    }

    pub(super) async fn load_session_create_agents(&self, host_id: &str) -> AppResult<()> {
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            (token, state.session_management.begin_agents(host_id))
        });
        match self
            .shared
            .backend
            .load_session_create_agents(host_id)
            .await
        {
            Ok(agents) => {
                let agents = agents.into_iter().map(Into::into).collect();
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .apply_agents(generation, host_id, agents)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_agents(generation, host_id, error.clone())
                });
                Err(error)
            }
        }
    }

    pub(super) async fn load_session_create_support(&self, host_id: &str) -> AppResult<()> {
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            (
                token,
                state.session_management.begin_create_support(host_id),
            )
        });
        match self.shared.backend.session_create_supported(host_id).await {
            Ok(supported) => {
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .apply_create_support(generation, host_id, supported)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_create_support(generation, host_id, error.clone())
                });
                Err(error)
            }
        }
    }

    pub(super) async fn load_host_model_catalog(
        &self,
        host_id: &str,
        instance_id: Option<&str>,
    ) -> AppResult<()> {
        let Some((token, generation)) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            if state.session_management.has_active_session() {
                return None;
            }
            // The action reads a Host catalog, not a session catalog. It may
            // define the host-level projection only while no conversation is
            // open; an open conversation always keeps its active scope.
            state.session_management.set_scope(host_id, None);
            Some((token, state.session_management.begin_catalog()))
        }) else {
            return Ok(());
        };
        match self
            .shared
            .backend
            .load_host_model_catalog(host_id, instance_id)
            .await
        {
            Ok(catalog) => {
                self.shared.commit(&token, |state| {
                    state.session_management.apply_catalog(generation, catalog)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_catalog(generation, error.clone())
                });
                Err(error)
            }
        }
    }

    pub(super) async fn load_session_model_catalog(&self, session: &SessionRef) -> AppResult<()> {
        let (token, generation, active, agent_id, needs_hydrate) =
            self.shared.mutate_mut(|state| {
                let token = state.identity_scope();
                let active = state.session_management.is_active_session(session);
                let generation = if active {
                    state.session_management.begin_catalog()
                } else {
                    state.session_management.begin_inspection_catalog(session)
                };
                let agent_id = state
                    .session_management
                    .agent_id_for(&session.host_id, &session.session_id);
                let needs_hydrate = !state
                    .session_management
                    .has_catalog_for(&session.host_id, &session.session_id);
                (token, generation, active, agent_id, needs_hydrate)
            });
        if needs_hydrate {
            if let Some(agent_id) = agent_id.as_deref() {
                if let Ok(Some(cached)) = self
                    .shared
                    .backend
                    .cached_model_catalog(&session.host_id, agent_id)
                    .await
                {
                    self.shared.commit(&token, |state| {
                        state.session_management.seed_agent_catalog(
                            &session.host_id,
                            agent_id,
                            cached,
                        );
                    });
                }
            }
        }
        match self
            .shared
            .backend
            .load_session_model_catalog(&session.key())
            .await
        {
            Ok(catalog) => {
                if let Some(agent_id) = agent_id.as_deref() {
                    let _ = self
                        .shared
                        .backend
                        .save_model_catalog(&session.host_id, agent_id, &catalog)
                        .await;
                }
                self.shared.commit(&token, |state| {
                    if active {
                        state.session_management.apply_catalog(generation, catalog)
                    } else {
                        state
                            .session_management
                            .apply_inspection_catalog(generation, catalog)
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    if active {
                        state
                            .session_management
                            .fail_catalog(generation, error.clone())
                    } else {
                        state
                            .session_management
                            .fail_inspection_catalog(generation, error.clone())
                    }
                });
                Err(error)
            }
        }
    }

    pub(super) async fn select_model(
        &self,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> AppResult<()> {
        let session = self.session()?;
        self.select_model_at(&session, provider, model, effort)
            .await
    }

    pub(super) async fn select_model_at(
        &self,
        session: &SessionRef,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> AppResult<()> {
        let choice = crate::api::ModelChoice {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        };
        // The active conversation and a non-active inspected session use
        // separate projection slots; both share the same catalog/selection
        // rules and the same identity fence.
        let (started, active) = self.shared.mutate_mut(|state| {
            let active = state.session_management.is_active_session(session);
            let contained = if active {
                state.session_management.contains(&choice)
            } else {
                state
                    .session_management
                    .inspection_contains(session, &choice)
            };
            if !contained {
                if active {
                    state.session_management.begin_selection(&choice, false);
                } else {
                    let _ = state
                        .session_management
                        .begin_inspection_selection(session, &choice, false);
                }
                return (None, active);
            }
            let token = state.identity_scope();
            let selection_generation = if active {
                state.session_management.begin_selection(&choice, true)
            } else {
                state
                    .session_management
                    .begin_inspection_selection(session, &choice, true)
            };
            (Some((token, selection_generation)), active)
        });
        let Some((token, selection_generation)) = started else {
            return Err(AppError::new(ErrorCode::StaleCatalog));
        };
        match self
            .shared
            .backend
            .select_session_model(&session.key(), provider, model, effort)
            .await
        {
            Ok(handle) => {
                if let Some(error) = super::conversation::command_handle_failure(&handle) {
                    self.shared.commit(&token, |state| {
                        if active {
                            state
                                .session_management
                                .fail_selection(selection_generation, error.clone())
                        } else {
                            state
                                .session_management
                                .fail_inspection_selection(selection_generation, error.clone())
                        }
                    });
                    return Err(error);
                }
                if handle.model_selection.is_none() {
                    let error = AppError::new(ErrorCode::UnknownResult);
                    self.shared.commit(&token, |state| {
                        if active {
                            state
                                .session_management
                                .fail_selection(selection_generation, error.clone())
                        } else {
                            state
                                .session_management
                                .fail_inspection_selection(selection_generation, error.clone())
                        }
                    });
                    return Err(error);
                }
                // Commit the receipt and open the read-back generation in one
                // transaction so a passive model read started while the
                // selection was in flight cannot overwrite the read-back.
                let Some(model_generation) = self
                    .shared
                    .commit(&token, |state| {
                        if active {
                            state
                                .session_management
                                .confirm_selection(selection_generation, &handle)
                        } else {
                            state
                                .session_management
                                .confirm_inspection_selection(selection_generation, &handle)
                        }
                    })
                    .flatten()
                else {
                    return Ok(());
                };
                if let Ok(model) = self.shared.backend.read_session_model(&session.key()).await {
                    self.shared.commit(&token, |state| {
                        if active {
                            state
                                .session_management
                                .apply_session_model(model_generation, model)
                        } else {
                            state
                                .session_management
                                .apply_inspection_session_model(model_generation, model)
                        }
                    });
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    if active {
                        state
                            .session_management
                            .fail_selection(selection_generation, error.clone())
                    } else {
                        state
                            .session_management
                            .fail_inspection_selection(selection_generation, error.clone())
                    }
                });
                Err(error)
            }
        }
    }

    pub(super) async fn create_session(
        &self,
        host_id: &str,
        request: crate::app_state::snapshot::SessionCreateRequest,
    ) -> AppResult<()> {
        let preferred_agent = request.instance_id.clone();
        let created_cwd = request.cwd.clone();
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            (token, state.session_management.begin_create(host_id))
        });
        let input = CreateSessionInput {
            cwd: request.cwd,
            workspace_id: request.workspace_id,
            agent_preset: request.agent_preset,
            preferred_session_id: request.preferred_session_id,
        };
        match self
            .shared
            .backend
            .create_session(host_id, input, request.instance_id.as_deref())
            .await
        {
            Ok(handle) => {
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        state.session_management.apply_create(generation, &handle)
                    })
                    .is_some();
                if applied {
                    self.insert_created_row(
                        host_id,
                        &handle,
                        preferred_agent.as_deref(),
                        created_cwd,
                    );
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_create(generation, error.clone())
                });
                Err(error)
            }
        }
    }

    pub(super) async fn fork_session(&self) -> AppResult<()> {
        let session = self.session()?;
        self.fork_session_at(&session).await
    }

    pub(super) async fn fork_session_at(&self, session: &SessionRef) -> AppResult<()> {
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            // A fork mutates the target session; it does not change what the
            // user is inspecting. Keep the management scope on the open or
            // attached session and retain the confirmed child independently.
            (token, state.session_management.begin_fork(&session.host_id))
        });
        match self.shared.backend.fork_session(&session.key()).await {
            Ok(outcome) => {
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        state.session_management.apply_fork(generation, &outcome)
                    })
                    .unwrap_or(false);
                if applied {
                    self.insert_forked_row(&session.host_id, session);
                    self.load_fork_child(&token, &session.host_id, generation)
                        .await;
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_fork(generation, error.clone())
                });
                Err(error)
            }
        }
    }

    /// Read the confirmed child after a fork. A failure keeps the fork result.
    pub(super) async fn load_fork_child(
        &self,
        scope: &ScopeToken,
        host_id: &str,
        token: crate::app_state::stores::op_fence::OpToken,
    ) {
        let child = {
            let state = self.shared.state.lock().expect("app state");
            state.session_management.snapshot().fork.child_session_id
        };
        let Some(child_id) = child else {
            return;
        };
        let child = SessionRef::new(host_id, child_id);
        match self.shared.backend.load_session_details(&child.key()).await {
            Ok(summary) => {
                let row_summary = summary.clone();
                let detail = AppSessionDetail::from_summary(host_id, summary);
                self.shared.commit(scope, |state| {
                    state.session_list.upsert_row(host_id, &row_summary, &[]);
                    state.session_management.apply_fork_child(token, detail)
                });
            }
            Err(error) => {
                self.shared.commit(scope, |state| {
                    state
                        .session_management
                        .fail_fork_child(token, AppError::from(error))
                });
            }
        }
    }

    /// Insert the row a confirmed create returned, without a list refresh.
    fn insert_created_row(
        &self,
        host_id: &str,
        handle: &CommandHandle,
        preferred_agent: Option<&str>,
        cwd: Option<String>,
    ) {
        let Some(receipt) = handle.lifecycle_receipt.as_ref() else {
            return;
        };
        if !matches!(receipt.disposition.as_str(), "READY" | "READY_WITH_WARNING")
            || receipt.session_id.is_empty()
        {
            return;
        }
        let now = crate::util::now_unix_ms();
        let (agent_id, agent) = self.shared.update(|state| {
            let agent_id = state.session_list.resolve_agent_id(preferred_agent);
            let agent = agent_id
                .as_deref()
                .and_then(|id| state.session_list.agent(id).cloned());
            (agent_id, agent)
        });
        let summary = crate::api::SessionSummary {
            session_id: receipt.session_id.clone(),
            title: String::new(),
            cwd: cwd.unwrap_or_default(),
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
            running: false,
            agent_available: agent.as_ref().is_none_or(|agent| agent.is_online),
            blank: true,
            parent_session_id: String::new(),
            origin: String::new(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id: agent_id.unwrap_or_default(),
            needs_confirmation: false,
        };
        self.shared.update(|state| {
            state
                .session_list
                .insert_created(host_id, &summary, agent.as_ref());
        });
    }

    /// Insert the confirmed fork child from the receipt plus the parent row.
    ///
    /// The follow-up details read replaces this provisional row when the source
    /// can describe the child.
    fn insert_forked_row(&self, host_id: &str, parent: &SessionRef) {
        let (child_id, parent_row) = {
            let state = self.shared.state.lock().expect("app state");
            (
                state.session_management.snapshot().fork.child_session_id,
                state
                    .session_list
                    .row(&parent.host_id, &parent.session_id)
                    .cloned(),
            )
        };
        let Some(child_id) = child_id else {
            return;
        };
        let now = crate::util::now_unix_ms();
        let (instance_id, agent) = self.shared.update(|state| {
            let instance_id = parent_row
                .as_ref()
                .map(|row| row.instance_id.clone())
                .filter(|id| !id.is_empty())
                .or_else(|| state.session_list.resolve_agent_id(None))
                .unwrap_or_default();
            let agent = state.session_list.agent(&instance_id).cloned();
            (instance_id, agent)
        });
        let summary = crate::api::SessionSummary {
            session_id: child_id,
            title: parent_row
                .as_ref()
                .map(|row| row.title.clone())
                .unwrap_or_default(),
            cwd: parent_row
                .as_ref()
                .map(|row| row.cwd.clone())
                .unwrap_or_default(),
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
            running: false,
            agent_available: parent_row.as_ref().is_none_or(|row| row.agent_available),
            blank: false,
            parent_session_id: parent.session_id.clone(),
            origin: "fork".to_owned(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id,
            needs_confirmation: false,
        };
        self.shared.update(|state| {
            state
                .session_list
                .insert_created(host_id, &summary, agent.as_ref());
        });
    }
}
