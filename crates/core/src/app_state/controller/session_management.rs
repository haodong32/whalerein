//! Model catalog, model selection, session details, create and fork intents.

use super::*;

impl AppController {
    pub(super) async fn load_model_catalog(&self) -> AppResult<()> {
        let session = self.session()?;
        let (token, catalog_generation, model_generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            let catalog_generation = state.session_management.begin_catalog();
            let model_generation = state.session_management.prepare_session_model_read();
            (token, catalog_generation, model_generation)
        });
        let key = session.key();
        match self.shared.backend.load_model_catalog(&key).await {
            Ok(catalog) => {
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
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            (token, state.session_management.begin_session_model())
        });
        match self.shared.backend.read_session_model(&session.key()).await {
            Ok(model) => {
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .apply_session_model(generation, model)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_session_model(generation, error.clone())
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
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            // The action reads a Host catalog, not a session catalog. Rebind the
            // scope even when the open session belongs to the same Host so its
            // passive model and selection cannot stand in for a new session.
            state.session_management.set_scope(host_id, None);
            (token, state.session_management.begin_catalog())
        });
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
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            (token, state.session_management.begin_catalog())
        });
        match self
            .shared
            .backend
            .load_session_model_catalog(&session.key())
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
        let contained = {
            let state = self.shared.state.lock().expect("app state");
            state.session_management.contains(&choice)
        };
        if !contained {
            self.shared.update(|state| {
                state.session_management.begin_selection(&choice, false);
            });
            return Err(AppError::new(ErrorCode::StaleCatalog));
        }
        let (token, selection_generation, model_generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            let selection_generation = state.session_management.begin_selection(&choice, true);
            let model_generation = state.session_management.prepare_session_model_read();
            (token, selection_generation, model_generation)
        });
        match self
            .shared
            .backend
            .select_session_model(&session.key(), provider, model, effort)
            .await
        {
            Ok(handle) => {
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .apply_selection_receipt(selection_generation, &handle)
                });
                if let Ok(model) = self.shared.backend.read_session_model(&session.key()).await {
                    self.shared.commit(&token, |state| {
                        state
                            .session_management
                            .apply_session_model(model_generation, model)
                    });
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_selection(selection_generation, error.clone())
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
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.identity_scope();
            state.session_management.set_scope(host_id, None);
            (token, state.session_management.begin_create())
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
                self.shared.commit(&token, |state| {
                    state.session_management.apply_create(generation, &handle)
                });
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
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            (token, state.session_management.begin_fork())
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
                let detail = AppSessionDetail::from_summary(host_id, summary);
                self.shared.commit(scope, |state| {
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
}
