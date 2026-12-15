//! Session inventory, source catalogs, detail queries, creation and forking.

use super::*;

impl Core {
    /// Reject a key whose Host this profile does not authorize before I/O.
    ///
    /// Scope authorization is checked at the operation boundary so a key that
    /// was valid at resolution time cannot be used after revocation or after
    /// this profile stopped authorizing that Host.
    pub(crate) fn authorized_session(&self, key: &SessionKey) -> CoreResult<()> {
        if key.session_id.is_empty() {
            return Err(CoreError::InvalidInput("session identity missing".into()));
        }
        self.ensure_authorized_host(&key.host_id)?;
        if self.runtime.is_revoked() {
            return Err(CoreError::Revoked);
        }
        Ok(())
    }

    pub async fn sessions(&self, host_id: &str) -> CoreResult<SessionList> {
        self.sessions_for(host_id, None).await
    }

    /// List sessions, optionally filtered to one shared instance. The filter
    /// is resolved and validated before the request leaves the device; the
    /// cache still keys rows by `(host_id, public session_id)`.
    pub async fn sessions_for(
        &self,
        host_id: &str,
        instance_id: Option<&str>,
    ) -> CoreResult<SessionList> {
        self.ensure_authorized_host(host_id)?;
        if let Some(selector) = instance_id {
            let id = match self.list_sources(host_id).await {
                Ok(catalog) => catalog.resolve_agent(selector)?.agent_id.clone(),
                Err(error) if session_inventory_unavailable(&error) => {
                    let cached_id = self.cached_sources(host_id).and_then(|catalog| {
                        catalog
                            .resolve_agent(selector)
                            .ok()
                            .map(|agent| agent.agent_id.clone())
                    });
                    return self.cached_session_inventory(
                        host_id,
                        cached_id.as_deref().or(Some(selector)),
                        error,
                    );
                }
                Err(error) => return Err(error),
            };
            return self.query_sessions(host_id, Some(&id)).await;
        }
        match self.query_sessions(host_id, None).await {
            Err(error) if matches!(error.code(), "selection_required" | "instance_unavailable") => {
                let catalog = self.list_sources(host_id).await?;
                let mut sessions = Vec::new();
                let mut complete = true;
                let mut remote = false;
                let mut cached = false;
                for instance in &catalog.instances {
                    match self.query_sessions(host_id, Some(&instance.agent_id)).await {
                        Ok(list) => {
                            remote |= list.source == "remote";
                            cached |= list.source == "cache";
                            complete &= list.complete;
                            sessions.extend(list.sessions);
                        }
                        Err(error)
                            if session_inventory_unavailable(&error)
                                || error.code() == "instance_unavailable" =>
                        {
                            complete = false
                        }
                        Err(error) => return Err(error),
                    }
                }
                if !remote && !cached && !complete {
                    return Err(CoreError::Unavailable(
                        "No Agent session inventory could be read".into(),
                    ));
                }
                crate::cache::sort_sessions(&mut sessions);
                let source = match (remote, cached) {
                    (true, true) => "mixed",
                    (false, true) => "cache",
                    _ => "remote",
                };
                Ok(SessionList {
                    sessions,
                    source: source.into(),
                    complete,
                })
            }
            result => result,
        }
    }

    pub(super) fn cached_session_inventory(
        &self,
        host_id: &str,
        agent_id: Option<&str>,
        error: CoreError,
    ) -> CoreResult<SessionList> {
        let mut sessions = self.sync_service()?.load_sessions(host_id)?;
        if let Some(agent_id) = agent_id {
            sessions.retain(|session| session.instance_id == agent_id);
        }
        if sessions.is_empty() {
            return Err(error);
        }
        Ok(SessionList {
            sessions,
            source: "cache".into(),
            complete: false,
        })
    }

    async fn query_sessions(
        &self,
        host_id: &str,
        instance_filter: Option<&str>,
    ) -> CoreResult<SessionList> {
        let mut all_sessions = Vec::new();
        let mut cursor: Option<String> = None;
        let mut first_page = true;
        for _ in 0..100 {
            let payload = RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::ListSessions(
                    ListSessions {
                        instance_id: instance_filter.map(str::to_owned),
                        cursor: cursor.clone(),
                        limit: 200,
                    },
                )),
            };
            match self.query(host_id, payload).await {
                Ok(response) => {
                    let list = match response.payload {
                        Some(whalerein_proto::response_payload::Payload::SessionList(list)) => list,
                        _ => return Err(CoreError::Internal("unexpected query response".into())),
                    };
                    if instance_filter.is_some_and(|agent_id| {
                        list.sessions
                            .iter()
                            .any(|session| session.instance_id != agent_id)
                    }) {
                        return Err(CoreError::Internal(
                            "session inventory crossed Agent scope".into(),
                        ));
                    }
                    all_sessions.extend(list.sessions.into_iter().map(Into::into));
                    let next = list.next_cursor.filter(|next| {
                        !next.is_empty() && cursor.as_deref() != Some(next.as_str())
                    });
                    match next {
                        Some(next) => {
                            cursor = Some(next);
                            first_page = false;
                        }
                        None => {
                            let mut sessions: Vec<SessionSummary> = all_sessions;
                            crate::cache::sort_sessions(&mut sessions);
                            // A complete remote listing replaces the cached one, so
                            // deleted/archived sessions cannot survive offline.
                            let cache = self.cache()?;
                            match instance_filter {
                                Some(agent_id) => cache.replace_sessions_for(
                                    host_id,
                                    Some(agent_id),
                                    &sessions,
                                    "remote",
                                    true,
                                )?,
                                None => {
                                    cache.replace_sessions(host_id, &sessions, "remote", true)?
                                }
                            }
                            return Ok(SessionList {
                                sessions,
                                source: "remote".into(),
                                complete: true,
                            });
                        }
                    }
                }
                Err(error) if first_page && session_inventory_unavailable(&error) => {
                    return self.cached_session_inventory(host_id, instance_filter, error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(CoreError::Internal(
            "session list pagination did not converge".into(),
        ))
    }

    /// Alias kept for the architecture's `listSessions()` shape.
    #[cfg(test)]
    pub async fn list_sessions(&self, host_id: &str) -> CoreResult<SessionList> {
        self.sessions(host_id).await
    }

    /// Negotiated routed-source contract version for one Host.
    ///
    /// Zero means the peer advertised no routed contract; base session
    /// operations keep working against it, but routed operations refuse.
    #[must_use]
    pub fn routing_version(&self, host_id: &str) -> u32 {
        self.runtime.routing_version(host_id)
    }

    /// Cached catalog for one Host, or `None` when none was fetched in this
    /// process. The value is authority-scoped and never shared across Hosts.
    #[must_use]
    pub fn cached_sources(&self, host_id: &str) -> Option<SourceCatalog> {
        self.source_catalogs
            .lock()
            .expect("source catalog lock")
            .get(host_id)
            .cloned()
    }

    /// Store a catalog only when it advances the visibility generation.
    ///
    /// A delayed page from an older generation can never roll back the view
    /// this client already has for the Host.
    fn store_source_catalog(&self, host_id: &str, catalog: SourceCatalog) -> SourceCatalog {
        let mut catalogs = self.source_catalogs.lock().expect("source catalog lock");
        if let Some(current) = catalogs.get(host_id) {
            if current.visibility_generation > catalog.visibility_generation {
                return current.clone();
            }
        }
        catalogs.insert(host_id.to_owned(), catalog.clone());
        catalog
    }

    /// Fetch the checked source catalog from one Host and cache it.
    ///
    /// The catalog requires the caller's read right and the routed contract;
    /// a peer that advertises no routed contract fails before any source
    /// disclosure. Fetching a catalog grants no mutation or approval right.
    pub async fn list_sources(&self, host_id: &str) -> CoreResult<SourceCatalog> {
        self.ensure_authorized_host(host_id)?;
        let negotiated = self.ensure_routing_version(host_id).await?;
        if negotiated == 0 {
            return Err(CoreError::ProtocolIncompatible);
        }
        let response = self
            .query(
                host_id,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ListSources(
                        ListSources {},
                    )),
                },
            )
            .await
            .map_err(|error| match error.code() {
                // A routed peer that cannot answer its own catalog is speaking
                // an unsupported contract, not exposing a transient failure.
                "unsupported_capability" | "invalid_argument" => CoreError::ProtocolIncompatible,
                _ => error,
            })?;
        let catalog = match response.payload {
            Some(whalerein_proto::response_payload::Payload::SourceCatalog(catalog)) => {
                SourceCatalog::from(catalog)
            }
            _ => {
                return Err(CoreError::Internal(
                    "unexpected source catalog response".into(),
                ))
            }
        };
        // The catalog must name the contract this channel negotiated. A
        // mismatch is rejected before any instance is used.
        if catalog.routing_version != negotiated {
            return Err(CoreError::ProtocolIncompatible);
        }
        Ok(self.store_source_catalog(host_id, catalog))
    }

    /// Read the Host's canonical, display-safe runtime snapshot.
    ///
    /// This is one diagnostics query: the returned value is the exact document
    /// the Host serves to `/debug/state`, not a client probe or directory
    /// inference. A Host that cannot answer is an explicit `unavailable` or
    /// protocol error rather than an empty report.
    pub async fn runtime_snapshot(&self, host_id: &str) -> CoreResult<RuntimeSnapshot> {
        let response = self
            .query(
                host_id,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::GetRuntimeSnapshot(
                            whalerein_proto::GetRuntimeSnapshot {},
                        ),
                    ),
                },
            )
            .await?;
        let view = match response.payload {
            Some(whalerein_proto::response_payload::Payload::RuntimeSnapshot(view)) => view,
            None => {
                return Err(CoreError::Internal(
                    "Host returned no runtime snapshot".into(),
                ))
            }
            _ => {
                return Err(CoreError::Internal(
                    "unexpected Host runtime snapshot response".into(),
                ))
            }
        };
        RuntimeSnapshot::from_wire_json(&view.snapshot)
            // A Host that serves a document this Core cannot decode is speaking
            // an unsupported diagnostics contract, not experiencing a transient
            // internal failure. Terminal `protocol_version_incompatible` (exit
            // 9, `upgrade`) tells the user to align client and Host versions.
            .map_err(|_| CoreError::ProtocolIncompatible)
    }

    /// Ensure the channel is negotiated and return its routed version.
    pub(super) async fn ensure_routing_version(&self, host_id: &str) -> CoreResult<u32> {
        self.ensure_authorized_host(host_id)?;
        let _ = self.ensure_channel(host_id, false).await?;
        let version = self.runtime.routing_version(host_id);
        if version == 0 {
            // A peer that predates routed sources cannot carry an instance
            // selector or the public approval digest. There is no compatible
            // mode: the client and Host must be upgraded together.
            return Err(CoreError::ProtocolIncompatible);
        }
        Ok(version)
    }

    /// Resolve an optional instance selector before any source dispatch.
    ///
    /// A routed peer resolves zero (unavailable), one (used directly) or
    /// several (selection required) eligible instances. A named instance must
    /// exist in the checked catalog and be online.
    async fn select_instance(
        &self,
        host_id: &str,
        selector: Option<&str>,
    ) -> CoreResult<Option<String>> {
        self.ensure_routing_version(host_id).await?;
        let selector = selector.map(str::trim).filter(|value| !value.is_empty());
        let Some(selector) = selector else {
            let catalog = self.list_sources(host_id).await?;
            let eligible = catalog.eligible();
            return match eligible.as_slice() {
                [] => Err(CoreError::InstanceUnavailable {
                    instance_id: "none eligible".into(),
                }),
                [single] => Ok(Some(single.agent_id.clone())),
                many => Err(CoreError::SelectionRequired {
                    candidates: bounded_instance_candidates(many),
                }),
            };
        };
        let catalog = self.list_sources(host_id).await?;
        let instance = catalog
            .resolve_agent(selector)
            .map_err(|error| match error {
                CoreError::NotFound(_) => CoreError::InstanceUnavailable {
                    instance_id: selector.to_owned(),
                },
                error => error,
            })?;
        if !instance.eligible() {
            return Err(CoreError::InstanceUnavailable {
                instance_id: selector.to_owned(),
            });
        }
        Ok(Some(instance.agent_id.clone()))
    }

    pub async fn get_session(&self, key: &SessionKey) -> CoreResult<SessionSummary> {
        self.authorized_session(key)?;
        if let Some(session) = self.cache()?.get_session(key)? {
            return Ok(session);
        }
        self.fetch_session(key).await
    }

    /// Read the live summary, falling back to an authorized cached session
    /// only when the Host cannot answer a read.
    pub async fn session_details(&self, key: &SessionKey) -> CoreResult<(SessionSummary, bool)> {
        self.authorized_session(key)?;
        match self.fetch_session(key).await {
            Ok(summary) => Ok((summary, false)),
            Err(error) if session_inventory_unavailable(&error) => self
                .cache()?
                .get_session(key)?
                .map(|summary| (summary, true))
                .ok_or(error),
            Err(error) => Err(error),
        }
    }

    async fn fetch_session(&self, key: &SessionKey) -> CoreResult<SessionSummary> {
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::GetSession(
                        GetSession {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        let summary = match response.payload {
            Some(whalerein_proto::response_payload::Payload::SessionInfo(summary)) => {
                SessionSummary::from(summary)
            }
            _ => return Err(CoreError::Internal("unexpected session response".into())),
        };
        let sync = self.sync_service()?;
        sync.store_sessions(host, std::slice::from_ref(&summary), "remote", true)?;
        Ok(summary)
    }

    pub(super) async fn agent_capabilities(
        &self,
        host_id: &str,
        agent_id: &str,
    ) -> CoreResult<whalerein_proto::HostCapabilities> {
        let response = self
            .query(
                host_id,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::GetHostCapabilities(
                            whalerein_proto::GetHostCapabilities {
                                agent_id: agent_id.to_owned(),
                            },
                        ),
                    ),
                },
            )
            .await
            .map_err(|error| {
                if error.code() == "unsupported_capability" {
                    CoreError::Unsupported
                } else {
                    error
                }
            })?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::HostCapabilities(caps)) => Ok(caps),
            None => Ok(whalerein_proto::HostCapabilities::default()),
            _ => Err(CoreError::Internal(
                "unexpected Agent capabilities response".into(),
            )),
        }
    }

    /// Read optional operations for the selected Agent.
    pub async fn host_capabilities(&self, host_id: &str) -> CoreResult<HostCapabilities> {
        let agent_id = self.required_agent(host_id, None).await?;
        self.agent_capabilities(host_id, &agent_id)
            .await
            .map(Into::into)
    }

    pub(super) async fn required_agent(
        &self,
        host_id: &str,
        selector: Option<&str>,
    ) -> CoreResult<String> {
        self.select_instance(host_id, selector)
            .await?
            .ok_or(CoreError::ProtocolIncompatible)
    }

    /// Read the currently eligible Agents that advertise session creation.
    pub async fn session_create_agents(&self, host_id: &str) -> CoreResult<Vec<SourceInstance>> {
        let catalog = self.list_sources(host_id).await?;
        let mut agents = Vec::new();
        for agent in catalog
            .instances
            .into_iter()
            .filter(SourceInstance::eligible)
        {
            if self
                .agent_capabilities(host_id, &agent.agent_id)
                .await?
                .session_create
            {
                agents.push(agent);
            }
        }
        Ok(agents)
    }

    pub async fn session_create_supported(&self, host_id: &str) -> CoreResult<bool> {
        Ok(!self.session_create_agents(host_id).await?.is_empty())
    }

    /// Reject create values the Host would reject in preflight.
    ///
    /// These rules describe the request, not Host state: blank option values,
    /// a relative working directory, and a working directory plus workspace
    /// together can never succeed, so the client fails before submitting a
    /// lifecycle command that could otherwise create an unclear journal entry.
    fn validate_create_input(input: &CreateSessionInput) -> CoreResult<()> {
        for (name, value) in [
            ("cwd", &input.cwd),
            ("workspace", &input.workspace_id),
            ("preset", &input.agent_preset),
            ("session id", &input.preferred_session_id),
        ] {
            if let Some(value) = value {
                if value.trim().is_empty() {
                    return Err(CoreError::InvalidInput(format!(
                        "create {name} must not be blank"
                    )));
                }
            }
        }
        if input.cwd.is_some() && input.workspace_id.is_some() {
            return Err(CoreError::InvalidInput(
                "create cwd and workspace are mutually exclusive".into(),
            ));
        }
        if let Some(cwd) = &input.cwd {
            if !is_absolute_host_path(cwd) {
                return Err(CoreError::InvalidInput(
                    "create cwd must be an absolute Host path".into(),
                ));
            }
        }
        Ok(())
    }

    pub async fn create_session(
        &self,
        host_id: &str,
        input: CreateSessionInput,
    ) -> CoreResult<CommandHandle> {
        self.create_session_in(host_id, input, None).await
    }

    /// Create a session on one explicit source instance.
    ///
    /// The selector resolves before any create command is journaled: zero
    /// eligible instances are unavailable, one is used directly and several
    /// require an explicit choice. A legacy peer accepts no selector.
    pub async fn create_session_in(
        &self,
        host_id: &str,
        input: CreateSessionInput,
        instance_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        Self::validate_create_input(&input)?;
        let agent_id = self.required_agent(host_id, instance_id).await?;
        if !self
            .agent_capabilities(host_id, &agent_id)
            .await?
            .session_create
        {
            return Err(CoreError::Unsupported);
        }
        let handle = self
            .control(
                host_id,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::CreateSession(
                        whalerein_proto::CreateSession {
                            cwd: input.cwd,
                            workspace_id: input.workspace_id,
                            agent_preset: input.agent_preset,
                            preferred_session_id: input.preferred_session_id,
                            agent_id,
                        },
                    )),
                },
            )
            .await?;
        let handle = if handle.status == OnlineStatus::HostAccepted {
            self.await_command_terminal(host_id, handle).await?
        } else {
            handle
        };
        if handle.status == OnlineStatus::Succeeded && handle.lifecycle_receipt.is_none() {
            return Err(CoreError::UnknownResult);
        }
        Ok(handle)
    }

    /// Fork the latest complete source prefix without starting the child.
    ///
    /// A confirmed child is only described completely once its working
    /// directory is known. Callers that show the child location should use
    /// [`Core::fork_session_outcome`] so an unreadable directory is reported
    /// instead of silently omitted.
    #[cfg(test)]
    pub async fn fork_session(&self, key: &SessionKey) -> CoreResult<CommandHandle> {
        Ok(self.fork_session_outcome(key).await?.handle)
    }

    /// Fork and resolve the confirmed child's working directory.
    ///
    /// Fork creates a child that shares the parent's working directory; the
    /// child summary is a second, best-effort read. Its failure cannot undo the
    /// fork, so it is returned as an explicit error code next to the handle
    /// rather than dropped.
    pub async fn fork_session_outcome(&self, key: &SessionKey) -> CoreResult<ForkOutcome> {
        let handle = self.fork_session_receipt(key).await?;
        let created = handle.lifecycle_receipt.as_ref().is_some_and(|receipt| {
            !receipt.session_id.is_empty()
                && matches!(receipt.disposition.as_str(), "READY" | "READY_WITH_WARNING")
        });
        let mut outcome = ForkOutcome {
            handle,
            working_directory: None,
            working_directory_error: None,
        };
        if !created {
            return Ok(outcome);
        }
        let child = outcome
            .handle
            .lifecycle_receipt
            .as_ref()
            .map(|receipt| receipt.session_id.clone())
            .unwrap_or_default();
        let child_key = SessionKey {
            host_id: key.host_id.clone(),
            session_id: child,
        };
        match self.get_session(&child_key).await {
            Ok(summary) if !summary.cwd.is_empty() => outcome.working_directory = Some(summary.cwd),
            Ok(_) => outcome.working_directory_error = Some("not_available".into()),
            Err(error) => outcome.working_directory_error = Some(error.code().to_owned()),
        }
        Ok(outcome)
    }

    async fn fork_session_receipt(&self, key: &SessionKey) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let agent = match self.required_session_agent(key).await {
            Ok(agent) => agent,
            Err(error) if error.code() == "not_found" => {
                // The authorized Host proved the parent is missing before a
                // command existed. Preserve the lifecycle reason without
                // minting a request or claiming a child.
                return Ok(CommandHandle {
                    request_id: String::new(),
                    command_id: String::new(),
                    status: OnlineStatus::Failed,
                    message_id: None,
                    delivery_id: None,
                    model_selection: None,
                    lifecycle_receipt: Some(LifecycleReceipt {
                        session_id: String::new(),
                        parent_session_id: None,
                        operation: "fork".into(),
                        disposition: "FAILED".into(),
                        warning_code: None,
                        operation_id: None,
                        phase: Some("PREFLIGHT".into()),
                        reason_code: Some("SOURCE_NOT_FOUND".into()),
                        retryable: false,
                        reconcile_mode: None,
                        reconcile_key: Some(key.session_id.clone()),
                        warning_detail: None,
                    }),
                    question_receipt: None,
                });
            }
            Err(error) => return Err(error),
        };
        if !self
            .agent_capabilities(&key.host_id, &agent)
            .await?
            .session_fork
        {
            return Err(CoreError::Unsupported);
        }
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ForkSession(
                        whalerein_proto::ForkSession {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        let handle = if handle.status == OnlineStatus::HostAccepted {
            self.await_command_terminal(host, handle).await?
        } else {
            handle
        };
        if handle.status == OnlineStatus::Succeeded
            && !handle.lifecycle_receipt.as_ref().is_some_and(|r| {
                r.operation == "fork"
                    && (r.parent_session_id.as_deref() == Some(session_id)
                        || (matches!(r.disposition.as_str(), "FAILED" | "UNKNOWN")
                            && r.reconcile_key.as_deref() == Some(session_id)))
            })
        {
            return Err(CoreError::UnknownResult);
        }
        Ok(handle)
    }

    /// Synchronize the Source-owned committed conversation through opaque cursors.
    #[cfg(test)]
    pub async fn sync_session(&self, key: &SessionKey) -> CoreResult<u64> {
        self.authorized_session(key)?;
        let mut conversation = crate::conversation::Conversation::default();
        self.sync_conversation(
            key,
            &mut conversation,
            true,
            true,
            "",
            &mut watch::AcceptAll,
        )
        .await
    }

    /// Fetch the cached session list without a network call.
    pub fn cached_sessions(&self, host_id: &str) -> CoreResult<Vec<SessionSummary>> {
        self.sync_service()?.load_sessions(host_id)
    }

    /// Return persisted local `seen_updated_at_unix_ms` watermarks for one Host.
    pub fn session_seen_marks(
        &self,
        host_id: &str,
    ) -> CoreResult<std::collections::HashMap<String, i64>> {
        Ok(self.cache()?.session_seen_marks(host_id)?)
    }

    /// Persist a monotonic local seen watermark for one session.
    pub fn mark_session_seen(&self, key: &SessionKey, seen_at_unix_ms: i64) -> CoreResult<()> {
        self.cache()?
            .mark_session_seen(&key.host_id, &key.session_id, seen_at_unix_ms)?;
        Ok(())
    }

    pub fn cached_messages(
        &self,
        key: &SessionKey,
    ) -> CoreResult<Vec<crate::conversation::ConversationMessage>> {
        Ok(self.cache()?.history_messages(key)?)
    }

    /// Read the locally cached recent-history window written by paged
    /// observation, falling back to an empty list when none is persisted.
    pub(crate) fn cached_recent_messages(
        &self,
        key: &SessionKey,
    ) -> CoreResult<Vec<crate::conversation::ConversationMessage>> {
        let Some(recent) = self.cache()?.recent_history(key)? else {
            return Ok(Vec::new());
        };
        let request = crate::history::HistoryPageRequest::new(key.clone());
        Ok(self.cached_recent_page(&request, &recent)?.messages)
    }

    // -----------------------------------------------------------------
    // Conversation drafts
    // -----------------------------------------------------------------
}

/// Bounded, secret-free candidate list for an ambiguous instance choice.
fn bounded_instance_candidates(instances: &[&SourceInstance]) -> String {
    const MAX_INSTANCES: usize = 8;
    const MAX_CHARS: usize = 64;
    let mut shown = instances
        .iter()
        .take(MAX_INSTANCES)
        .map(|instance| {
            let label = if instance.name.trim().is_empty() {
                instance.agent_id.as_str()
            } else {
                instance.name.as_str()
            };
            format!(
                "{} ({})",
                instance.agent_id,
                label.chars().take(MAX_CHARS).collect::<String>()
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    if instances.len() > MAX_INSTANCES {
        shown.push_str(&format!(" and {} more", instances.len() - MAX_INSTANCES));
    }
    shown
}

fn session_inventory_unavailable(error: &CoreError) -> bool {
    matches!(
        error,
        CoreError::HostOffline | CoreError::Timeout | CoreError::Unavailable(_)
    )
}
