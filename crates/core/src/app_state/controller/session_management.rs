//! Model catalog, model selection, session details, create and fork intents.

use crate::app_state::stores::op_fence::OpToken;

use super::*;

impl AppController {
    /// Persist the newest fenced in-memory model for one session.
    ///
    /// The fenced projection is the source of truth. Reading it again under
    /// the persistence lock means an older accepted read that finishes after a
    /// newer selection can only write the newer model, never overwrite it.
    async fn persist_latest_session_model(&self, host_id: &str, session_id: &str) {
        if host_id.is_empty() || session_id.is_empty() {
            return;
        }
        let _persist = self.shared.session_model_persist.lock().await;
        let latest = {
            let state = self.shared.state.lock().expect("app state");
            state
                .session_management
                .cached_session_model(host_id, session_id)
        };
        if let Some(model) = latest {
            let _ = self
                .shared
                .backend
                .save_session_model(host_id, session_id, &model)
                .await;
        }
    }

    /// Resolve the authoritative persisted `(host, session) -> Agent` mapping.
    ///
    /// The backend reports an explicit [`CachedAgentLookup`]: `Found` is an
    /// authoritative mapping, `Absent` is an authoritative miss (the session is
    /// unmapped/deleted, so a stale memo must not win), and `Unsupported` keeps
    /// the memo fallback for read-only, scenario and fake backends. A cache
    /// error also falls back to the memo without pruning. When neither cache
    /// nor memo resolves, `load_session_details` (GetSession) is tried before
    /// pruning; a successful details read writes through to the cache and memo.
    async fn resolve_session_agent(
        &self,
        token: &ScopeToken,
        host_id: &str,
        session_id: &str,
    ) -> Option<String> {
        if host_id.is_empty() || session_id.is_empty() {
            return None;
        }
        let mut authoritative_absent = false;
        match self
            .shared
            .backend
            .cached_session_agent(host_id, session_id)
            .await
        {
            Ok(CachedAgentLookup::Found(agent_id)) if !agent_id.is_empty() => {
                let recorded = self.shared.commit(token, |state| {
                    state
                        .session_management
                        .record_session_agent(host_id, session_id, &agent_id);
                });
                recorded?;
                return Some(agent_id);
            }
            Ok(CachedAgentLookup::Unsupported) => {
                if let Some(agent_id) = self.memo_session_agent(host_id, session_id) {
                    return Some(agent_id);
                }
            }
            Ok(CachedAgentLookup::Absent) | Ok(CachedAgentLookup::Found(_)) => {
                // Authoritative absence: do not trust a stale memo, but let the
                // details fallback below recover a live mapping if one exists.
                authoritative_absent = true;
            }
            Err(_) => {
                if let Some(agent_id) = self.memo_session_agent(host_id, session_id) {
                    return Some(agent_id);
                }
            }
        }

        // No usable cache/memo mapping: ask the Host for the session details.
        // Offline/unsupported errors are ignored; the normal cache-hit path
        // never reaches this point.
        let key = crate::api::SessionKey {
            host_id: host_id.to_owned(),
            session_id: session_id.to_owned(),
        };
        if let Ok(details) = self.shared.backend.load_session_details(&key).await {
            if !details.instance_id.is_empty() {
                let agent_id = details.instance_id;
                let recorded = self.shared.commit(token, |state| {
                    state
                        .session_management
                        .record_session_agent(host_id, session_id, &agent_id);
                });
                recorded?;
                return Some(agent_id);
            }
        }

        if authoritative_absent {
            let _ = self.shared.commit(token, |state| {
                state
                    .session_management
                    .forget_session_agent(host_id, session_id);
            });
        }
        None
    }

    fn memo_session_agent(&self, host_id: &str, session_id: &str) -> Option<String> {
        self.shared
            .state
            .lock()
            .expect("app state")
            .session_management
            .agent_id_for(host_id, session_id)
    }

    async fn hydrate_cached_model_catalog(
        &self,
        token: &ScopeToken,
        host_id: &str,
        agent_id: &str,
    ) {
        if let Ok(Some(cached)) = self
            .shared
            .backend
            .cached_model_catalog(host_id, agent_id)
            .await
        {
            self.shared.commit(token, |state| {
                state
                    .session_management
                    .seed_agent_catalog(host_id, agent_id, cached);
            });
        }
    }

    /// Persist the live catalog and explicitly decide whether the captured
    /// catalog generation may still apply.
    ///
    /// Mapping refreshes happen before and after the conditional write so the
    /// memo and local cache stay aligned, but their incidental fence
    /// invalidation is not the apply gate. `catalog_generation_is_current`
    /// explicitly checks the target, captured generation and resolved Agent;
    /// only `true` lets the caller apply. A false result for an older target or
    /// generation leaves any newer projection untouched.
    async fn persist_model_catalog(
        &self,
        token: &ScopeToken,
        session: &SessionRef,
        agent_id: Option<&str>,
        catalog: &crate::api::ModelCatalog,
        generation: OpToken,
        active: bool,
    ) -> bool {
        let host_id = session.host_id.as_str();
        let session_id = session.session_id.as_str();
        let Some(agent_id) = agent_id else {
            return self
                .catalog_generation_current(token, session, active, generation, None)
                .await;
        };
        // The session may have been reassigned while the live read was in
        // flight. Refresh the mapping before writing so the old projection is
        // invalidated and the returned catalog is not persisted under the old
        // Agent. The backend then re-checks the mapping atomically with the
        // cache write, closing the window between check and write.
        if self
            .resolve_session_agent(token, host_id, session_id)
            .await
            .as_deref()
            != Some(agent_id)
        {
            // Explicitly close the captured generation even if the refresh did
            // not happen to invalidate it as a side effect.
            let _ = self
                .catalog_generation_current(token, session, active, generation, Some(agent_id))
                .await;
            return false;
        }
        if !self.shared.scope_accepts(token) {
            return false;
        }
        let _ = self
            .shared
            .backend
            .save_model_catalog_for_session(host_id, session_id, agent_id, catalog)
            .await;
        // Refresh on both outcomes so the memo reflects any mapping that moved
        // before/after the atomic write. The explicit validation below decides
        // whether this catalog may still apply; it does not rely on the refresh
        // having invalidated the fence incidentally.
        let _ = self.resolve_session_agent(token, host_id, session_id).await;
        self.catalog_generation_current(token, session, active, generation, Some(agent_id))
            .await
    }

    async fn catalog_generation_current(
        &self,
        token: &ScopeToken,
        session: &SessionRef,
        active: bool,
        generation: OpToken,
        expected_agent: Option<&str>,
    ) -> bool {
        self.shared
            .commit(token, |state| {
                state.session_management.catalog_generation_is_current(
                    session,
                    active,
                    generation,
                    expected_agent,
                )
            })
            .unwrap_or(false)
    }

    pub(super) async fn load_model_catalog(&self) -> AppResult<()> {
        let session = self.session()?;
        let token = self.shared.host_scope();
        // The active path keeps its existing no-hydration semantics; it still
        // resolves the authoritative Agent so a cold-start catalog write is
        // keyed to the right per-Agent cache entry.
        let agent_id = self
            .resolve_session_agent(&token, &session.host_id, &session.session_id)
            .await;
        let Some((catalog_generation, model_generation)) = self.shared.mutate_mut(|state| {
            if !state.scope_accepts(&token) || !state.session_management.is_active_session(&session)
            {
                return None;
            }
            let catalog_generation = state.session_management.begin_catalog();
            let model_generation = state.session_management.prepare_session_model_read();
            Some((catalog_generation, model_generation))
        }) else {
            return Ok(());
        };
        let key = session.key();
        let (catalog_result, model_result) = tokio::join!(
            self.shared.backend.load_model_catalog(&key),
            self.shared.backend.read_session_model(&key),
        );
        match catalog_result {
            Ok(catalog) => {
                let apply = self
                    .persist_model_catalog(
                        &token,
                        &session,
                        agent_id.as_deref(),
                        &catalog,
                        catalog_generation,
                        true,
                    )
                    .await;
                if apply {
                    self.shared.commit(&token, |state| {
                        state
                            .session_management
                            .apply_catalog(catalog_generation, catalog)
                    });
                }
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
        if let Ok(model) = model_result {
            let applied = self
                .shared
                .commit(&token, |state| {
                    state
                        .session_management
                        .apply_session_model(model_generation, model)
                })
                .unwrap_or(false);
            if applied {
                self.persist_latest_session_model(&session.host_id, &session.session_id)
                    .await;
            }
        }
        Ok(())
    }

    pub(super) async fn read_session_model(&self) -> AppResult<()> {
        let session = self.session()?;
        self.load_session_model(&session).await
    }

    pub(super) async fn load_session_model(&self, session: &SessionRef) -> AppResult<()> {
        let token = self.shared.host_scope();
        // Bind the active/inspection target and its fence before the Agent
        // resolver (which may await a slow GetSession). A later load for another
        // session can then take ownership of the inspection projection and
        // invalidate this generation without this stalled read moving the
        // target back after it resumes.
        let Some((generation, active)) = self.shared.mutate_mut(|state| {
            if !state.scope_accepts(&token) {
                return None;
            }
            let active = state.session_management.is_active_session(session);
            let generation = if active {
                state.session_management.begin_session_model()
            } else {
                state
                    .session_management
                    .begin_inspection_session_model(session)
            };
            Some((generation, active))
        }) else {
            return Ok(());
        };
        let agent_id = self
            .resolve_session_agent(&token, &session.host_id, &session.session_id)
            .await;
        let Some(hydrate_agent) = self.shared.mutate_mut(|state| {
            if !state.scope_accepts(&token) {
                return None;
            }
            Some(
                state
                    .session_management
                    .needs_catalog_seed(&session.host_id, &session.session_id)
                    .then(|| agent_id.clone())
                    .flatten(),
            )
        }) else {
            return Ok(());
        };
        if let Some(agent_id) = hydrate_agent.as_deref() {
            self.hydrate_cached_model_catalog(&token, &session.host_id, agent_id)
                .await;
        }
        if let Ok(Some(cached_model)) = self
            .shared
            .backend
            .cached_session_model(&session.host_id, &session.session_id)
            .await
        {
            self.shared.commit(&token, |state| {
                state.session_management.seed_cached_session_model(
                    &session.host_id,
                    &session.session_id,
                    cached_model,
                );
            });
        }
        match self.shared.backend.read_session_model(&session.key()).await {
            Ok(model) => {
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        if active {
                            state
                                .session_management
                                .apply_session_model(generation, model)
                        } else {
                            state
                                .session_management
                                .apply_inspection_session_model(generation, model)
                        }
                    })
                    .unwrap_or(false);
                if applied {
                    self.persist_latest_session_model(&session.host_id, &session.session_id)
                        .await;
                }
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
            let token = state.scope(AccountScope::Same);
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
            let token = state.scope(AccountScope::Same);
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
            let token = state.scope(AccountScope::Same);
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
                        .apply_create_agents(generation, host_id, agents)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.commit(&token, |state| {
                    state
                        .session_management
                        .fail_create_agents(generation, host_id, error.clone())
                });
                Err(error)
            }
        }
    }

    pub(super) async fn load_session_create_support(&self, host_id: &str) -> AppResult<()> {
        let (token, generation) = self.shared.mutate_mut(|state| {
            let token = state.scope(AccountScope::Same);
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
            let token = state.scope(AccountScope::Same);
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
        let token = self.shared.host_scope();
        // Bind target/fence before resolving the Agent for the same reason as
        // load_session_model: a slow GetSession for X must not replay a target
        // switch over a newer inspection for Z.
        let Some((generation, active)) = self.shared.mutate_mut(|state| {
            if !state.scope_accepts(&token) {
                return None;
            }
            let active = state.session_management.is_active_session(session);
            let generation = if active {
                state.session_management.begin_catalog()
            } else {
                state.session_management.begin_inspection_catalog(session)
            };
            Some((generation, active))
        }) else {
            return Ok(());
        };
        let agent_id = self
            .resolve_session_agent(&token, &session.host_id, &session.session_id)
            .await;
        let Some(needs_hydrate) = self.shared.mutate_mut(|state| {
            if !state.scope_accepts(&token) {
                return None;
            }
            Some(
                state
                    .session_management
                    .needs_catalog_seed(&session.host_id, &session.session_id),
            )
        }) else {
            return Ok(());
        };
        if needs_hydrate {
            if let Some(agent_id) = agent_id.as_deref() {
                self.hydrate_cached_model_catalog(&token, &session.host_id, agent_id)
                    .await;
            }
        }
        match self
            .shared
            .backend
            .load_session_model_catalog(&session.key())
            .await
        {
            Ok(catalog) => {
                let apply = self
                    .persist_model_catalog(
                        &token,
                        session,
                        agent_id.as_deref(),
                        &catalog,
                        generation,
                        active,
                    )
                    .await;
                if apply {
                    self.shared.commit(&token, |state| {
                        if active {
                            state.session_management.apply_catalog(generation, catalog)
                        } else {
                            state
                                .session_management
                                .apply_inspection_catalog(generation, catalog)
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
            let token = state.scope(AccountScope::Same);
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
                // Commit the receipt, update the effective session model from
                // `receipt.selected`, and advance the read-back generation in
                // one atomic transaction so the UI clears its loading state and
                // moves the active checkmark in the same snapshot.
                let has_selected = handle
                    .model_selection
                    .as_ref()
                    .and_then(|receipt| receipt.selected.as_ref())
                    .is_some();
                let Some((model_generation, _)) = self
                    .shared
                    .commit(&token, |state| {
                        let model_generation = if active {
                            state
                                .session_management
                                .confirm_selection(selection_generation, &handle)
                        } else {
                            state
                                .session_management
                                .confirm_inspection_selection(selection_generation, &handle)
                        }?;
                        let persisted = state
                            .session_management
                            .cached_session_model(&session.host_id, &session.session_id);
                        Some((model_generation, persisted))
                    })
                    .flatten()
                else {
                    return Ok(());
                };
                self.persist_latest_session_model(&session.host_id, &session.session_id)
                    .await;
                // Only fall back to a remote read-back when the receipt did not
                // include the confirmed choice.
                if !has_selected {
                    if let Ok(model) = self.shared.backend.read_session_model(&session.key()).await
                    {
                        let applied = self
                            .shared
                            .commit(&token, |state| {
                                if active {
                                    state
                                        .session_management
                                        .apply_session_model(model_generation, model)
                                } else {
                                    state
                                        .session_management
                                        .apply_inspection_session_model(model_generation, model)
                                }
                            })
                            .unwrap_or(false);
                        if applied {
                            self.persist_latest_session_model(
                                &session.host_id,
                                &session.session_id,
                            )
                            .await;
                        }
                    }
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
            let token = state.scope(AccountScope::Same);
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
                        state.session_management.apply_create(generation, &handle);
                        insert_created_row_in_state(
                            state,
                            host_id,
                            &handle,
                            preferred_agent.as_deref(),
                            created_cwd.clone(),
                        );
                    })
                    .is_some();
                if applied {
                    // Recording is part of the confirmed-create transition; a
                    // fork never records, and a rejected create never reaches
                    // this branch. Persistence is best-effort: the created
                    // Session already exists and must not be reported as failed
                    // because the local preference could not be written.
                    if confirmed_create_receipt(&handle).is_some() {
                        self.record_create_preference(
                            &token,
                            host_id,
                            preferred_agent.as_deref().unwrap_or(""),
                            created_cwd.as_deref().unwrap_or(""),
                        )
                        .await;
                    }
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
            let token = state.scope(AccountScope::Same);
            // A fork mutates the target session; it does not change what the
            // user is inspecting. Keep the management scope on the open or
            // attached session and retain the confirmed child independently.
            (token, state.session_management.begin_fork(&session.host_id))
        });
        match self.shared.backend.fork_session(&session.key()).await {
            Ok(outcome) => {
                let inline_child = outcome
                    .handle
                    .lifecycle_receipt
                    .as_ref()
                    .and_then(|receipt| receipt.session.as_deref())
                    .cloned();
                let applied = self
                    .shared
                    .commit(&token, |state| {
                        let applied = state.session_management.apply_fork(generation, &outcome);
                        if applied {
                            if let Some(summary) = inline_child.as_ref() {
                                let detail = AppSessionDetail::from_summary(
                                    &session.host_id,
                                    summary.clone(),
                                );
                                state
                                    .session_list
                                    .upsert_row(&session.host_id, summary, &[]);
                                state
                                    .session_management
                                    .apply_fork_child(generation, detail);
                            } else {
                                insert_forked_row_in_state(state, &session.host_id, session);
                            }
                        }
                        applied
                    })
                    .unwrap_or(false);
                if applied && inline_child.is_none() {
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

    /// Persist the confirmed create-sheet choice and project it immediately.
    ///
    /// The projection keeps the create sheet current without reloading the
    /// list; the persisted row seeds the next session-list load and dies with
    /// the identity. A read-only or scenario backend may accept the write
    /// without storing it.
    async fn record_create_preference(
        &self,
        token: &ScopeToken,
        host_id: &str,
        agent_id: &str,
        cwd: &str,
    ) {
        if !self.shared.scope_accepts(token) {
            return;
        }
        let _ = self
            .shared
            .backend
            .save_create_preference(host_id, agent_id, cwd)
            .await;
        let _ = self.shared.commit(token, |state| {
            state
                .session_list
                .apply_create_preference(host_id, Some((agent_id, cwd)));
        });
    }
}

/// Insert the row a confirmed create returned, without a list refresh.
fn insert_created_row_in_state(
    state: &mut AppState,
    host_id: &str,
    handle: &CommandHandle,
    preferred_agent: Option<&str>,
    cwd: Option<String>,
) {
    let Some(receipt) = confirmed_create_receipt(handle) else {
        return;
    };
    let now = crate::util::now_unix_ms();
    let agent_id = state.session_list.resolve_agent_id(preferred_agent);
    let agent = agent_id
        .as_deref()
        .and_then(|id| state.session_list.agent(id).cloned());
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
    state
        .session_list
        .insert_created(host_id, &summary, agent.as_ref());
}

/// Insert the confirmed fork child from the receipt plus the parent row.
///
/// The follow-up details read replaces this provisional row when the source
/// can describe the child.
fn insert_forked_row_in_state(state: &mut AppState, host_id: &str, parent: &SessionRef) {
    let Some(child_id) = state.session_management.snapshot().fork.child_session_id else {
        return;
    };
    let parent_row = state
        .session_list
        .row(&parent.host_id, &parent.session_id)
        .cloned();
    let now = crate::util::now_unix_ms();
    let instance_id = parent_row
        .as_ref()
        .map(|row| row.instance_id.clone())
        .filter(|id| !id.is_empty())
        .or_else(|| state.session_list.resolve_agent_id(None))
        .unwrap_or_default();
    let agent = state.session_list.agent(&instance_id).cloned();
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
    state
        .session_list
        .insert_created(host_id, &summary, agent.as_ref());
}

/// The lifecycle receipt of a create whose Session identity was confirmed.
///
/// A transport success with a `FAILED`/`UNKNOWN` disposition is not a confirmed
/// create and must neither insert a row nor record the create preference.
fn confirmed_create_receipt(handle: &CommandHandle) -> Option<&crate::api::LifecycleReceipt> {
    handle.lifecycle_receipt.as_ref().filter(|receipt| {
        !receipt.session_id.is_empty()
            && matches!(receipt.disposition.as_str(), "READY" | "READY_WITH_WARNING")
    })
}
