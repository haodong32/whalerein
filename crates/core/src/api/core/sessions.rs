//! Session inventory, source catalogs, detail queries, creation and forking.

use std::collections::HashSet;

use super::*;

/// Largest page the Host serves for one session inventory read.
const SESSION_INVENTORY_PAGE_LIMIT: u32 = 200;

/// Full-inventory traversals allowed for one request.
///
/// The Host binds every page cursor to the exact ordered inventory it came
/// from. Concurrent session activity changes that inventory between pages and
/// the Host answers `snapshot_required`; Core restarts the traversal from a
/// fresh first page. A continuously changing inventory must not retry forever,
/// so the last attempt's error is surfaced.
const SESSION_INVENTORY_ATTEMPTS: usize = 3;

/// Pages one traversal may read before a Host is refused as non-terminating.
const SESSION_INVENTORY_MAX_PAGES: usize = 1_000;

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

    /// Request exactly one page of the unified session list.
    ///
    /// This is the only one-page listing entry point. The Host owns cross-Agent
    /// aggregation, active-first ordering, query/cwd/archive filtering and
    /// workspace summaries; Core forwards the opaque cursor unchanged and
    /// persists the returned page. Callers that need a complete inventory use
    /// [`Core::list_all_sessions`], which owns the drain policy.
    ///
    /// This public projection keeps the documented CLI contract: when the Host
    /// cannot answer a first page, the cached filtered inventory is served with
    /// `source: "cache"` instead of the transport error (see
    /// `docs/architecture/cli.md`). State-machine callers that paint cached rows
    /// themselves must use the crate-private `sessions_page_remote` so a real
    /// failure surfaces instead of a synthetic cache success.
    pub async fn sessions_page(&self, request: &SessionListRequest) -> CoreResult<SessionList> {
        match self.sessions_page_remote(request).await {
            Err(error) if request.cursor.is_none() && session_inventory_unavailable(&error) => {
                self.cached_session_inventory(request, error)
            }
            result => result,
        }
    }

    /// Request exactly one page of the unified session list, with no offline
    /// cache fallback.
    ///
    /// A Host that cannot answer a first page reports its transport failure.
    /// The app-state session list uses this read because it has already painted
    /// its cached rows ([`crate::app_state::stores::SessionListStore::apply_cached`])
    /// and must keep that content while surfacing the refresh failure, instead
    /// of showing a fake cache success whose `showing_cached` flag outlives the
    /// error and can trap the list in a permanent "connecting" state.
    ///
    /// Scope authorization is enforced here (before any I/O) for both entry
    /// points; its failures are never treated as a cache-fallback condition.
    pub(crate) async fn sessions_page_remote(
        &self,
        request: &SessionListRequest,
    ) -> CoreResult<SessionList> {
        self.ensure_authorized_host(&request.host_id)?;
        let host_id = request.host_id.as_str();
        let cursor = request
            .cursor
            .as_deref()
            .map(str::trim)
            .filter(|cursor| !cursor.is_empty())
            .map(str::to_owned);
        let instance_id = request
            .instance_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if instance_id.is_some() {
            // A named Agent is a routed-source selector. A peer without the
            // routed contract cannot answer it; aggregate listing stays a base
            // operation that every peer serves. The public projection above
            // still degrades an unreachable first page to its cached filtered
            // inventory, matching the base listing fallback; this strict read
            // reports the failure.
            self.ensure_routing_version(&request.host_id).await?;
        }
        let query = request.query.trim();
        let cwd = request
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty());
        let payload = RequestPayload {
            payload: Some(whalerein_proto::request_payload::Payload::ListSessions(
                ListSessions {
                    instance_id: instance_id.map(str::to_owned),
                    cursor: cursor.clone(),
                    limit: request.limit,
                    query: (!query.is_empty()).then(|| query.to_owned()),
                    include_archived: Some(request.include_archived),
                    cwd: cwd.map(str::to_owned),
                },
            )),
        };
        match self.query(host_id, payload).await {
            Ok(response) => {
                let list = match response.payload {
                    Some(whalerein_proto::response_payload::Payload::SessionList(list)) => list,
                    _ => return Err(CoreError::ProtocolIncompatible),
                };
                if instance_id.is_some_and(|agent_id| {
                    list.sessions
                        .iter()
                        .any(|session| session.instance_id != agent_id)
                }) {
                    // The request named one Agent; rows owned by another
                    // contradict the requested scope and must not flow into
                    // the filtered inventory or its cache writes.
                    return Err(CoreError::Security(
                        "session inventory crossed Agent scope".into(),
                    ));
                }
                let complete = list
                    .next_cursor
                    .as_deref()
                    .is_none_or(|cursor| cursor.is_empty());
                let page = SessionList::from_proto(list, "remote", complete);
                // Persist the page. Only a single complete page that covers the
                // whole Host inventory may replace cached membership: `complete`
                // alone only means "no next cursor", so the final page of a
                // multi-page listing must merge. A filtered page also merges so
                // the offline view keeps the sessions this page did not
                // describe. An archive-hidden page replaces the live membership
                // but preserves cached archived rows for the offline archived
                // view.
                // "Full inventory" means the request describes every workspace
                // and every search: a filtered page can never prove that a row
                // outside its filter scope was deleted.
                let full_inventory = query.is_empty() && cwd.is_none();
                let cache = self.cache()?;
                if cursor.is_none() && complete && full_inventory {
                    if request.include_archived {
                        match instance_id {
                            Some(agent_id) => cache.replace_sessions_for(
                                host_id,
                                Some(agent_id),
                                &page.sessions,
                                "remote",
                                true,
                            )?,
                            None => {
                                cache.replace_sessions(host_id, &page.sessions, "remote", true)?
                            }
                        }
                    } else {
                        cache.replace_sessions_preserving_archived(
                            host_id,
                            instance_id,
                            &page.sessions,
                            "remote",
                            true,
                        )?;
                    }
                } else {
                    self.sync_service()?.store_sessions(
                        host_id,
                        &page.sessions,
                        "remote",
                        complete,
                    )?;
                }
                if cursor.is_none() {
                    self.diagnostics
                        .record_resume_timing("sessions_loaded", "succeeded", None);
                }
                Ok(page)
            }
            Err(error) => Err(error),
        }
    }

    /// First-page convenience: exactly one `ListSessions` request, no drain.
    pub async fn sessions(&self, host_id: &str) -> CoreResult<SessionList> {
        self.sessions_page(&SessionListRequest::first_page(host_id))
            .await
    }

    /// First-page convenience for one explicitly selected Agent.
    pub async fn sessions_for(
        &self,
        host_id: &str,
        instance_id: Option<&str>,
    ) -> CoreResult<SessionList> {
        let mut request = SessionListRequest::first_page(host_id);
        request.instance_id = instance_id.map(str::to_owned);
        self.sessions_page(&request).await
    }

    /// Read one Host's complete matching session inventory.
    ///
    /// This is the single listing entry point for clients that need the whole
    /// filtered inventory rather than one page. Core owns the policy the
    /// shells share: page-size defaults and bounds, Agent id/display-name
    /// resolution with the offline cached-catalog fallback, draining the
    /// Host's opaque cursor, restarting a traversal whose cursor the Host
    /// invalidated as `snapshot_required`, and refusing a repeated cursor so a
    /// faulty Host cannot loop. The returned list carries no continuation.
    pub async fn list_all_sessions(
        &self,
        request: &SessionInventoryRequest,
    ) -> CoreResult<SessionList> {
        let agent_id = self.session_inventory_agent(request).await?;
        let page_limit = session_inventory_page_limit(request.page_limit);
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self
                .drain_session_inventory(request, agent_id.as_deref(), page_limit)
                .await
            {
                Ok(list) => return Ok(list),
                // The inventory changed between pages. Restart from a fresh
                // first page; the partial assembly is discarded so a session
                // is never listed twice.
                Err(error)
                    if session_cursor_stale(&error) && attempt < SESSION_INVENTORY_ATTEMPTS =>
                {
                    continue
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Resolve a listing Agent selector to the stable id the Host filters by.
    ///
    /// Like `agent show`, `session create` and `session models`, the selector
    /// may be a stable id or an exact unique display name. When the Host
    /// cannot be read because it is offline, a cached catalog still resolves
    /// the name; otherwise the selector is passed through so cached rows can
    /// still be projected by id.
    async fn session_inventory_agent(
        &self,
        request: &SessionInventoryRequest,
    ) -> CoreResult<Option<String>> {
        let Some(selector) = request
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        match self.list_sources(&request.host_id).await {
            Ok(catalog) => match catalog.resolve_agent(selector) {
                Ok(agent) => Ok(Some(agent.agent_id.clone())),
                Err(CoreError::NotFound(_)) => Err(CoreError::InstanceUnavailable {
                    instance_id: selector.to_owned(),
                }),
                Err(error) => Err(error),
            },
            Err(error) if session_inventory_unavailable(&error) => {
                let cached = self.cached_sources(&request.host_id).and_then(|catalog| {
                    catalog
                        .resolve_agent(selector)
                        .ok()
                        .map(|agent| agent.agent_id.clone())
                });
                Ok(Some(cached.unwrap_or_else(|| selector.to_owned())))
            }
            Err(error) => Err(error),
        }
    }

    /// Walk every page of one inventory snapshot.
    async fn drain_session_inventory(
        &self,
        request: &SessionInventoryRequest,
        agent_id: Option<&str>,
        page_limit: u32,
    ) -> CoreResult<SessionList> {
        let mut sessions = Vec::new();
        let mut cursor: Option<String> = None;
        let mut visited: HashSet<String> = HashSet::new();
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > SESSION_INVENTORY_MAX_PAGES {
                return Err(CoreError::Internal(
                    "session inventory exceeded the page bound".into(),
                ));
            }
            let page = self
                .sessions_page(&SessionListRequest {
                    host_id: request.host_id.clone(),
                    instance_id: agent_id.map(str::to_owned),
                    cursor: cursor.clone(),
                    limit: page_limit,
                    query: request.query.clone(),
                    include_archived: request.include_archived,
                    cwd: None,
                })
                .await?;
            sessions.extend(page.sessions);
            match page.next_cursor {
                Some(next) => {
                    // A cursor Core already produced means the Host is serving
                    // a cycle. Stop here instead of repeating pages forever.
                    if !visited.insert(next.clone()) {
                        return Err(CoreError::Internal(
                            "Host repeated the session page cursor".into(),
                        ));
                    }
                    cursor = Some(next);
                }
                None => {
                    return Ok(SessionList {
                        sessions,
                        source: page.source,
                        complete: page.complete,
                        next_cursor: None,
                        archived_count: page.archived_count,
                        workspaces: page.workspaces,
                    })
                }
            }
        }
    }

    /// Offline fallback: project cached rows and re-apply the page filters.
    pub(super) fn cached_session_inventory(
        &self,
        request: &SessionListRequest,
        error: CoreError,
    ) -> CoreResult<SessionList> {
        let host_id = request.host_id.as_str();
        let mut sessions = self.sync_service()?.load_sessions(host_id)?;
        // Only a Host/Agent with no cached inventory at all is a transport
        // failure. A query that filters existing cache to zero rows is a
        // normal empty result, not an offline error.
        if sessions.is_empty() {
            return Err(error);
        }
        let instance_id = request
            .instance_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        if let Some(agent_id) = instance_id {
            sessions.retain(|session| session.instance_id == agent_id);
        }
        let cwd = request
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty());
        sessions.retain(|session| {
            cwd.is_none_or(|cwd| session.cwd == cwd)
                && crate::api::matches_session_query(&session.title, &session.cwd, &request.query)
        });
        // Counts and project summaries describe the filtered inventory before
        // the archive visibility filter, exactly like the Host projection.
        let archived_count = sessions.iter().filter(|session| session.archived).count() as u32;
        let workspaces = crate::cache::workspace_summaries(&sessions);
        if !request.include_archived {
            sessions.retain(|session| !session.archived);
        }
        crate::cache::sort_sessions(&mut sessions);
        Ok(SessionList {
            sessions,
            source: "cache".into(),
            complete: false,
            next_cursor: None,
            archived_count,
            workspaces,
        })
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
            _ => return Err(CoreError::ProtocolIncompatible),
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
            _ => return Err(CoreError::ProtocolIncompatible),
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

    pub(crate) fn cached_session(&self, key: &SessionKey) -> CoreResult<Option<SessionSummary>> {
        self.authorized_session(key)?;
        Ok(self.cache()?.get_session(key)?)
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
            _ => return Err(CoreError::ProtocolIncompatible),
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
            _ => Err(CoreError::ProtocolIncompatible),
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
    ///
    /// The additive `SourceCapabilities.session_create` flag is the one-read
    /// fast path. When any eligible Agent sets that flag, the Host is known to
    /// populate it and no per-Agent fallback is needed. Only when no eligible
    /// Agent advertises it (a pre-#185 Host omits the proto3 bool field) do we
    /// confirm create support through `GetHostCapabilities`.
    pub async fn session_create_agents(&self, host_id: &str) -> CoreResult<Vec<SourceInstance>> {
        let catalog = self.list_sources(host_id).await?;
        let eligible: Vec<SourceInstance> = catalog
            .instances
            .into_iter()
            .filter(SourceInstance::eligible)
            .collect();
        if eligible
            .iter()
            .any(|agent| agent.capabilities.session_create)
        {
            return Ok(eligible
                .into_iter()
                .filter(|agent| agent.capabilities.session_create)
                .collect());
        }
        let mut agents = Vec::new();
        for agent in eligible {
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
    /// The selector may be a stable Agent ID or an exact unique display name.
    /// `CreateSession.agent_id` always carries the stable public instance id, so
    /// a selector already known as a stable id in the cached catalog still
    /// submits in one round trip, while any other selector is resolved from the
    /// live catalog before dispatch. When omitted, resolves the sole eligible
    /// Agent first.
    pub async fn create_session_in(
        &self,
        host_id: &str,
        input: CreateSessionInput,
        instance_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        Self::validate_create_input(&input)?;
        let agent_id = match instance_id.map(str::trim).filter(|value| !value.is_empty()) {
            Some(explicit) => {
                self.ensure_routing_version(host_id).await?;
                if self.cached_sources(host_id).is_some_and(|catalog| {
                    catalog
                        .instances
                        .iter()
                        .any(|agent| agent.agent_id == explicit)
                }) {
                    explicit.to_owned()
                } else {
                    self.required_agent(host_id, Some(explicit)).await?
                }
            }
            None => self.required_agent(host_id, None).await?,
        };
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
            .await
            .map_err(|error| {
                if error.code() == "unsupported_capability" {
                    CoreError::Unsupported
                } else {
                    error
                }
            })?;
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
    /// When the `LifecycleReceipt` carries the confirmed child summary, the
    /// directory is resolved with zero extra round trips and cached locally.
    /// Otherwise falls back to a best-effort `get_session` read.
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
        if let Some(summary) = outcome
            .handle
            .lifecycle_receipt
            .as_ref()
            .and_then(|receipt| receipt.session.as_deref())
        {
            if let Ok(sync) = self.sync_service() {
                let _ = sync.store_sessions(
                    &key.host_id,
                    std::slice::from_ref(summary),
                    "remote",
                    true,
                );
            }
            if !summary.cwd.is_empty() {
                outcome.working_directory = Some(summary.cwd.clone());
            } else {
                outcome.working_directory_error = Some("not_available".into());
            }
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
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let handle = match self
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
            .await
        {
            Ok(handle) => handle,
            Err(error) if error.code() == "unsupported_capability" => {
                return Err(CoreError::Unsupported);
            }
            Err(error) if error.code() == "not_found" => {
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
                        session: None,
                    }),
                    question_receipt: None,
                });
            }
            Err(error) => return Err(error),
        };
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

    /// Read the Agent owning one cached session for cache-first resolution.
    ///
    /// The sealed session summary is the authenticated attribution; the
    /// readable index is derived from it and repaired when they differ. When
    /// the sealed summary names no Agent, the row is unmapped for attribution
    /// (the readable index may still serve this cache-first lookup). This works
    /// without a Host call, so a cold start or deep link can resolve a session's
    /// Agent even when the session list has not been loaded and the Host is
    /// offline.
    pub fn cached_session_agent(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> CoreResult<Option<String>> {
        if host_id.is_empty() || session_id.is_empty() {
            return Ok(None);
        }
        self.cache()?
            .cached_session_agent(host_id, session_id)
            .map_err(|error| CoreError::Cache(error.to_string()))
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

/// Bind one inventory page request to the Host's supported size.
///
/// The Host defaults a zero limit to 50 and clamps above 200. Core asks for the
/// largest page so a full inventory needs the fewest round trips, and clamps a
/// caller-provided size into the same range before sending any request.
fn session_inventory_page_limit(requested: Option<u32>) -> u32 {
    requested.map_or(SESSION_INVENTORY_PAGE_LIMIT, |limit| {
        limit.clamp(1, SESSION_INVENTORY_PAGE_LIMIT)
    })
}

/// Whether a failed page read invalidated its cursor.
///
/// The Host binds a cursor to the exact ordered inventory it came from, so a
/// session change between pages makes the next read `snapshot_required`. That
/// is the one listing failure Core recovers from; retrying a transport failure
/// or a policy error would duplicate work or mask the real outcome.
fn session_cursor_stale(error: &CoreError) -> bool {
    error.code() == "snapshot_required"
}
