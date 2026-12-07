use super::*;

#[uniffi::export]
impl MobileCore {
    /// List paired Hosts from Access. Unpaired calls fail with `not_paired`.
    pub fn hosts(&self) -> Result<Vec<HostSummary>, MobileError> {
        let hosts = self.run(QUERY_TIMEOUT, self.core.hosts())?;
        Ok(hosts.into_iter().map(HostSummary::from).collect())
    }

    /// List sessions for one Host, falling back to the local cache when the
    /// Host is offline. `source` is not exposed; callers refresh with
    /// `cachedSessions` when they need an explicit cache-only view.
    pub fn sessions(&self, host_id: String) -> Result<Vec<SessionSummaryView>, MobileError> {
        validate_id(&host_id)?;
        let list = self.run(QUERY_TIMEOUT, self.core.sessions(&host_id))?;
        Ok(list.sessions.into_iter().map(Into::into).collect())
    }

    /// List all visible Agents for the Host, including Agents that cannot create sessions.
    pub fn session_agents(
        &self,
        host_id: String,
    ) -> Result<Vec<crate::session_management::SourceInstanceView>, MobileError> {
        validate_id(&host_id)?;
        let catalog = self.run(QUERY_TIMEOUT, self.core.list_sources(&host_id))?;
        Ok(catalog.instances.into_iter().map(Into::into).collect())
    }

    /// Source capabilities for one Host-qualified session.
    ///
    /// The session is resolved through the Host's session list. A session that
    /// is not present fails with `not_found`; a Source that did not report
    /// capabilities fails with `unavailable`. No defaults are fabricated.
    pub fn capabilities(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<SessionCapabilitiesView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let list = self.run(QUERY_TIMEOUT, self.core.sessions(&host_id))?;
        let session = list
            .sessions
            .into_iter()
            .find(|session| session.session_id == session_id)
            .ok_or_else(MobileError::not_found)?;
        session
            .source_capabilities
            .map(SessionCapabilitiesView::from)
            .ok_or_else(MobileError::unavailable)
    }

    /// Committed messages cached for one Host-qualified session.
    ///
    /// Local-only: this never opens a channel. Order is Core's committed order;
    /// an empty cache returns an empty list and an unpaired profile fails with
    /// `not_paired`. The same projection is used for live `Message` events.
    pub fn cached_messages(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<Vec<MessageView>, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = SessionKey {
            host_id,
            session_id,
        };
        let messages = self.core.cached_messages(&key).map_err(MobileError::from)?;
        Ok(messages.iter().map(message_view).collect())
    }

    /// Cached sessions for one Host without a network call.
    pub fn cached_sessions(&self, host_id: String) -> Result<Vec<SessionSummaryView>, MobileError> {
        validate_id(&host_id)?;
        let sessions = self
            .core
            .cached_sessions(&host_id)
            .map_err(MobileError::from)?;
        Ok(sessions.into_iter().map(Into::into).collect())
    }

    /// The authoritative device connection for one Host.
    ///
    /// `None` means it was never opened; that is different from `offline`.
    pub fn host_connection(&self, host_id: String) -> Option<HostConnectionView> {
        validate_id(&host_id).ok()?;
        self.core.connection_snapshot(&host_id).map(connection_view)
    }

    /// Start the app-level probe: connect every Host and stream transitions.
    ///
    /// The connection is Host-scoped and survives session switches. Events are
    /// unscoped, so they are delivered with no session open and are not dropped
    /// when a watch is replaced.
    pub fn start_host_monitor(&self, host_ids: Vec<String>) {
        let mut hosts = Vec::new();
        for host_id in host_ids {
            if validate_id(&host_id).is_ok() && !hosts.contains(&host_id) {
                hosts.push(host_id);
            }
        }
        if let Some(abort) = self.monitor.lock().expect("monitor").take() {
            abort.abort();
        }
        if hosts.is_empty() {
            return;
        }
        let core = self.core.clone();
        let events = self.events.clone();
        let scope_hosts = hosts.clone();
        let task = self.runtime.handle.spawn(async move {
            let mut changes = core.subscribe_connections();
            for host_id in &scope_hosts {
                let core = core.clone();
                let host_id = host_id.clone();
                tokio::spawn(async move {
                    // A failure is reported through the snapshot; the probe
                    // itself must not abort the monitor.
                    let _ = core.connect_host(&host_id).await;
                });
            }
            loop {
                match changes.recv().await {
                    Ok(snapshot) if scope_hosts.contains(&snapshot.host_id) => {
                        push_host_connection(&events, &snapshot);
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        *self.monitor.lock().expect("monitor") = Some(task.abort_handle());
        *self.monitored.lock().expect("monitored") = hosts;
    }

    /// Stop the probe and close the Host connections it opened.
    pub fn stop_host_monitor(&self) {
        if let Some(abort) = self.monitor.lock().expect("monitor").take() {
            abort.abort();
        }
        let hosts = std::mem::take(&mut *self.monitored.lock().expect("monitored"));
        for host_id in hosts {
            self.core.disconnect_host(&host_id);
        }
    }

    // -----------------------------------------------------------------
    // Session management
    // -----------------------------------------------------------------

    /// Whether the Host advertises native session creation.
    ///
    /// A peer that predates the capability reports `false`; the caller must
    /// hide or disable creation instead of submitting a lifecycle command.
    pub fn session_create_supported(&self, host_id: String) -> Result<bool, MobileError> {
        validate_id(&host_id)?;
        self.run(QUERY_TIMEOUT, self.core.session_create_supported(&host_id))
    }

    /// List the Agents available for session creation on the selected Host.
    pub fn session_create_agents(
        &self,
        host_id: String,
    ) -> Result<Vec<crate::session_management::SourceInstanceView>, MobileError> {
        validate_id(&host_id)?;
        let agents = self.run(QUERY_TIMEOUT, self.core.session_create_agents(&host_id))?;
        Ok(agents.into_iter().map(Into::into).collect())
    }

    /// Create one Host session for an explicitly selected or sole eligible Agent.
    pub fn create_session(
        &self,
        host_id: String,
        input: crate::session_management::SessionCreateInputView,
    ) -> Result<crate::session_management::SessionCreateResultView, MobileError> {
        validate_id(&host_id)?;
        let agent_id = input.agent_id.clone();
        if let Some(agent_id) = &agent_id {
            validate_id(agent_id)?;
        }
        let input = crate::session_management::create_input(input)?;
        self.run(
            COMMAND_TIMEOUT,
            crate::session_management::create_session(
                &self.core,
                &host_id,
                input,
                agent_id.as_deref(),
            ),
        )
    }

    /// Checked source catalog for one Host.
    pub fn sources(
        &self,
        host_id: String,
    ) -> Result<crate::session_management::SourceCatalogView, MobileError> {
        validate_id(&host_id)?;
        self.run(
            QUERY_TIMEOUT,
            crate::session_management::source_catalog(&self.core, &host_id),
        )
    }

    /// List sessions for one Host, filtered to one source instance.
    pub fn sessions_in_instance(
        &self,
        host_id: String,
        instance_id: Option<String>,
    ) -> Result<Vec<SessionSummaryView>, MobileError> {
        validate_id(&host_id)?;
        if let Some(instance_id) = &instance_id {
            validate_id(instance_id)?;
        }
        let list = self.run(
            QUERY_TIMEOUT,
            self.core.sessions_for(&host_id, instance_id.as_deref()),
        )?;
        Ok(list.sessions.into_iter().map(Into::into).collect())
    }

    /// Read one Host-qualified session summary.
    pub fn session_details(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<crate::session_management::SessionDetailView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = crate::session_management::key(&host_id, &session_id);
        self.run(
            QUERY_TIMEOUT,
            crate::session_management::session_details(&self.core, &host_id, &key),
        )
    }

    /// Fork the latest complete native turn and resolve the child directory.
    pub fn fork_session_outcome(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<crate::session_management::ForkResultView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = crate::session_management::key(&host_id, &session_id);
        self.run(
            COMMAND_TIMEOUT,
            crate::session_management::fork_session_outcome(&self.core, &key),
        )
    }

    /// Read the current source model catalog. Offline values are never cached.
    pub fn model_catalog(
        &self,
        host_id: String,
    ) -> Result<crate::session_management::ModelCatalogView, MobileError> {
        validate_id(&host_id)?;
        self.run(
            QUERY_TIMEOUT,
            crate::session_management::model_catalog(&self.core, &host_id, None),
        )
    }

    /// Read models from the Agent that owns this session.
    pub fn session_model_catalog(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<crate::session_management::ModelCatalogView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = crate::session_management::key(&host_id, &session_id);
        let catalog = self.run(QUERY_TIMEOUT, self.core.list_session_models(&key))?;
        Ok(catalog.into())
    }

    /// Read the model catalog of one explicit source instance.
    pub fn model_catalog_in_instance(
        &self,
        host_id: String,
        instance_id: Option<String>,
    ) -> Result<crate::session_management::ModelCatalogView, MobileError> {
        validate_id(&host_id)?;
        if let Some(instance_id) = &instance_id {
            validate_id(instance_id)?;
        }
        self.run(
            QUERY_TIMEOUT,
            crate::session_management::model_catalog(&self.core, &host_id, instance_id.as_deref()),
        )
    }

    /// Read the passive session model observation without activating the
    /// session.
    pub fn read_session_model(
        &self,
        host_id: String,
        session_id: String,
    ) -> Result<crate::session_management::SessionModelView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        let key = crate::session_management::key(&host_id, &session_id);
        self.run(
            QUERY_TIMEOUT,
            crate::session_management::read_session_model(&self.core, &key),
        )
    }

    /// Submit exactly one native model selection. No prompt is sent.
    pub fn select_session_model(
        &self,
        host_id: String,
        session_id: String,
        provider: String,
        model: String,
        effort: Option<String>,
    ) -> Result<crate::session_management::ModelSelectionResultView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&provider)?;
        validate_id(&model)?;
        if let Some(effort) = &effort {
            validate_id(effort)?;
        }
        let key = crate::session_management::key(&host_id, &session_id);
        self.run(
            COMMAND_TIMEOUT,
            crate::session_management::select_session_model(
                &self.core, &key, &provider, &model, effort, None,
            ),
        )
    }

    /// Submit one model selection routed through an explicit source instance.
    #[allow(clippy::too_many_arguments)]
    pub fn select_session_model_in_instance(
        &self,
        host_id: String,
        session_id: String,
        provider: String,
        model: String,
        effort: Option<String>,
        instance_id: Option<String>,
    ) -> Result<crate::session_management::ModelSelectionResultView, MobileError> {
        validate_id(&host_id)?;
        validate_id(&session_id)?;
        validate_id(&provider)?;
        validate_id(&model)?;
        if let Some(effort) = &effort {
            validate_id(effort)?;
        }
        if let Some(instance_id) = &instance_id {
            validate_id(instance_id)?;
        }
        let key = crate::session_management::key(&host_id, &session_id);
        self.run(
            COMMAND_TIMEOUT,
            crate::session_management::select_session_model(
                &self.core,
                &key,
                &provider,
                &model,
                effort,
                instance_id.as_deref(),
            ),
        )
    }
}
