//! Commands, queue operations, messaging, approvals and questions.

use super::*;
use crate::commands::RecoveredCommand;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthorityDelivery {
    Fresh,
    Stale,
    GenerationChanged,
}

/// Signed validity window of a relayed Host authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AuthorityWindow {
    pub issued_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
}

impl Core {
    pub(super) fn outbound_envelope_bytes(&self, host_id: &str) -> u64 {
        let local = self.transport_budget().envelope_bytes;
        self.runtime
            .host_receive(host_id)
            .map_or(local, |peer| local.min(peer.envelope_bytes))
    }

    #[cfg(test)]
    pub(super) async fn command_service(&self) -> CoreResult<CommandService> {
        self.command_service_for_session(self.cloud_session_id()?.as_deref())
            .await
    }

    pub(super) async fn command_service_for_session(
        &self,
        expected: Option<&str>,
    ) -> CoreResult<CommandService> {
        let access = Arc::new(self.access_client().await?);
        if access.cloud_session_id() != expected {
            return Err(CoreError::AuthenticationRequired);
        }
        let mut service = CommandService::new(access, self.cache()?)
            .with_transport_budget(self.transport_budget())
            .with_admission(
                self.config_store(),
                self.options.data_dir.clone(),
                self.options.secrets.clone(),
            );
        // Query replies and command notices are routed by the one shared Host
        // connection owner for this Core instance. A watch or sibling command
        // keeps its separate waiter without displacing the connection.
        #[cfg(test)]
        if self
            .legacy_http_queries
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(service);
        }
        service = service.with_connections(self.connections.clone());
        Ok(service)
    }

    /// Resolve a Host that the current Access listing still advertises.
    #[cfg(test)]
    async fn live_authorized_host(&self, host_id: &str) -> CoreResult<String> {
        if host_id.trim().is_empty() {
            return Err(CoreError::InvalidInput("Host identity missing".into()));
        }
        if self
            .hosts()
            .await?
            .iter()
            .any(|host| host.host_id == host_id)
        {
            Ok(host_id.to_owned())
        } else {
            Err(CoreError::NotFound("Host is not authorized".into()))
        }
    }

    pub(super) fn confirmed_host_fingerprint(&self, host_id: &str) -> CoreResult<String> {
        let config = self.require_config()?;
        let pin = if host_id == config.host_id {
            config.host_fingerprint
        } else {
            // Each additional Host must have its own explicitly confirmed pin.
            config.host_fingerprints.get(host_id).cloned()
        };
        pin.ok_or_else(|| {
            CoreError::Conflict("Host fingerprint is missing; explicit pairing is required".into())
        })
    }

    /// The Host-owned grant identity bound to `host_id`, when the profile
    /// carries one. Absent means a legacy pairing and is not an error.
    #[cfg(test)]
    fn confirmed_host_grant_id(&self, host_id: &str) -> Option<String> {
        self.current_config()?
            .host_grant_id_for(host_id)
            .map(str::to_owned)
    }

    /// Access can refuse a connection while its Access policy source is
    /// unreachable. Resolve a refusal against the authority that owns the grant.
    pub(crate) async fn wait_host_transport(
        &self,
        host_id: &str,
        connection: &crate::connection::HostConnection,
        cancellation: &Cancellation,
    ) -> CoreResult<()> {
        match connection.wait_ready(cancellation).await {
            Err(CoreError::Unauthorized) => {
                self.access_client()
                    .await?
                    .host_authority(host_id)
                    .await
                    .map_err(CoreError::from)?;
                Err(CoreError::Unavailable(
                    "Access has not admitted the authorized Device".into(),
                ))
            }
            result => result,
        }
    }

    /// A new managed App session may reach Access before its first
    /// signed Host authority arrives. Retry only an explicit Access refusal
    /// while Access still confirms the exact Host grant.
    pub(crate) async fn ready_host_transport<T>(
        &self,
        host_id: &str,
        regional: Option<crate::account::native::RegionalSession>,
        cancellation: &Cancellation,
        prepare: impl Fn(&Arc<crate::connection::HostConnection>) -> T,
    ) -> CoreResult<(Arc<crate::connection::HostConnection>, T)> {
        let expected = self.cloud_session_id()?;
        let connection = self.host_connection_with(host_id, regional.clone()).await?;
        let prepared = prepare(&connection);
        let Some(regional) = regional else {
            self.wait_host_transport(host_id, &connection, cancellation)
                .await?;
            return Ok((connection, prepared));
        };
        match connection.wait_ready(cancellation).await {
            Ok(()) => return Ok((connection, prepared)),
            Err(CoreError::Unauthorized) => {}
            Err(error) => return Err(error),
        }
        drop(prepared);
        let pending = async {
            let mut delays = [250, 500, 1000, 2000, 3000].into_iter();
            loop {
                if self.cloud_session_id()? != expected {
                    return Err(CoreError::AuthenticationRequired);
                }
                self.check_managed_host_authority(host_id, regional.clone())
                    .await?;
                let Some(delay) = delays.next() else {
                    return Err(CoreError::Unavailable(
                        "waiting for the Hub to receive this Device's Access authorization".into(),
                    ));
                };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                if self.cloud_session_id()? != expected {
                    return Err(CoreError::AuthenticationRequired);
                }
                let connection = self
                    .host_connection_with(host_id, Some(regional.clone()))
                    .await?;
                let prepared = prepare(&connection);
                match connection.wait_ready(cancellation).await {
                    Ok(()) if self.cloud_session_id()? == expected => {
                        return Ok((connection, prepared));
                    }
                    Ok(()) => return Err(CoreError::AuthenticationRequired),
                    Err(CoreError::Unauthorized) => continue,
                    Err(error) => return Err(error),
                }
            }
        };
        tokio::select! {
            _ = cancellation.cancelled() => Err(CoreError::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(9), pending) => {
                result.unwrap_or_else(|_| Err(CoreError::Unavailable(
                    "waiting for the Hub to receive this Device's Access authorization".into(),
                )))
            }
        }
    }

    /// Decide whether a cached authority delivery is still usable.
    ///
    /// A Host restart clears its in-memory staging area and advances the
    /// connection generation, so a delivery cached against the previous
    /// generation must be relayed again. A cache entry recorded before any
    /// connection existed (generation zero) stays valid for the first one.
    pub(super) fn authority_delivery_state(
        cached_generation: u64,
        renew_after: i64,
        generation: u64,
        now: i64,
    ) -> AuthorityDelivery {
        if cached_generation != 0 && cached_generation != generation {
            return AuthorityDelivery::GenerationChanged;
        }
        if now < renew_after {
            AuthorityDelivery::Fresh
        } else {
            AuthorityDelivery::Stale
        }
    }

    /// The instant at which a relayed authority must be refreshed: half of its
    /// signed lifetime after issuance.
    pub(super) fn authority_renewal_instant(
        issued_at_unix_ms: i64,
        expires_at_unix_ms: i64,
    ) -> i64 {
        if expires_at_unix_ms <= issued_at_unix_ms {
            // Defensive: an empty or inverted window is already stale. It must
            // never schedule a renewal part-way between an impossible window;
            // validation rejects it before production reaches this helper.
            return expires_at_unix_ms;
        }
        let lifetime = expires_at_unix_ms - issued_at_unix_ms;
        issued_at_unix_ms.saturating_add(lifetime / 2)
    }

    /// Validate one signed authority window and return its renewal instant.
    ///
    /// An authority must carry a strictly positive signed lifetime
    /// (`issued_at < expires_at`) and must not already be expired. An empty
    /// (`issued_at == expires_at`) or inverted window is malformed and is
    /// rejected as protocol-incompatible, not as an ordinary expiry. A future
    /// `issued_at` is tolerated for clock skew while the window itself remains
    /// well-formed and unexpired.
    pub(super) fn validate_authority_window(window: AuthorityWindow, now: i64) -> CoreResult<i64> {
        if window.issued_at_unix_ms >= window.expires_at_unix_ms {
            return Err(CoreError::ProtocolIncompatible);
        }
        if window.expires_at_unix_ms <= now {
            return Err(CoreError::AuthenticationRequired);
        }
        Ok(Self::authority_renewal_instant(
            window.issued_at_unix_ms,
            window.expires_at_unix_ms,
        ))
    }

    fn authority_delivery_lock(&self, key: &str, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .authority_delivery_locks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prefix = format!("{session_id}|");
        locks.retain(|existing, lock| existing.starts_with(&prefix) || Arc::strong_count(lock) > 1);
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn authority_delivery_is_fresh(&self, key: &str, generation: u64, now: i64) -> bool {
        let mut deliveries = self
            .authority_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some((cached_generation, renew_after)) = deliveries.get(key).copied() else {
            return false;
        };
        match Self::authority_delivery_state(cached_generation, renew_after, generation, now) {
            AuthorityDelivery::Fresh => true,
            AuthorityDelivery::GenerationChanged => {
                // The Host restarts with a fresh in-memory staging area;
                // the cached relay is no longer staged, so re-deliver.
                deliveries.remove(key);
                false
            }
            AuthorityDelivery::Stale => false,
        }
    }

    pub(super) async fn deliver_authority_with<F, Fut>(
        &self,
        session_id: &str,
        host_id: &str,
        fetch_and_relay: F,
    ) -> CoreResult<()>
    where
        F: FnOnce(i64) -> Fut,
        Fut: std::future::Future<Output = CoreResult<AuthorityWindow>>,
    {
        let key = format!("{session_id}|{host_id}");
        let generation = self
            .connections
            .running(host_id)
            .map_or(0, |connection| connection.generation());
        if self.authority_delivery_is_fresh(&key, generation, crate::util::now_unix_ms()) {
            return Ok(());
        }
        let delivery_lock = self.authority_delivery_lock(&key, session_id);
        let _guard = delivery_lock.lock().await;
        let now = crate::util::now_unix_ms();
        let generation = self
            .connections
            .running(host_id)
            .map_or(0, |connection| connection.generation());
        if self.authority_delivery_is_fresh(&key, generation, now) {
            return Ok(());
        }
        let window = fetch_and_relay(now).await?;
        let renew_after = Self::validate_authority_window(window, now)?;
        let mut deliveries = self
            .authority_deliveries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A new session never reuses another session's cached delivery.
        let prefix = format!("{session_id}|");
        deliveries.retain(|key, _| key.starts_with(&prefix));
        deliveries.insert(key, (generation, renew_after));
        Ok(())
    }

    /// Fetch the Cloud-signed scoped authority for this Host, relay it through
    /// Access and cache it until its renewal instant.
    ///
    /// Only managed Cloud sessions carry one; standalone device tokens keep
    /// working without an authority because the Host does not gate them.
    pub(super) async fn deliver_authority(&self, host_id: &str) -> CoreResult<()> {
        let Some(session_id) = self.cloud_session_id()? else {
            return Ok(());
        };
        let session = session_id.clone();
        self.deliver_authority_with(&session_id, host_id, move |now| async move {
            let config = self.require_config()?;
            let account = self.account_client(false).await?;
            let raw = account
                .authority_for_host(host_id, &config.device_id)
                .await?;
            let authority =
                <whalerein_proto::ScopedAuthority as prost::Message>::decode(raw.as_slice())
                    .map_err(|_| CoreError::ProtocolIncompatible)?;
            if authority.session_id != session
                || authority.host_id != host_id
                || authority.device_id != config.device_id
            {
                return Err(CoreError::AuthenticationRequired);
            }
            let window = AuthorityWindow {
                issued_at_unix_ms: authority.issued_at_unix_ms,
                expires_at_unix_ms: authority.expires_at_unix_ms,
            };
            Self::validate_authority_window(window, now)?;
            let access = self.access_client().await?;
            access.relay_authority(host_id, &raw).await?;
            self.diagnostics
                .record_stage("core", "authority", "staged", "none");
            Ok(window)
        })
        .await
    }

    pub(crate) async fn ensure_channel(
        &self,
        host_id: &str,
        force_new: bool,
    ) -> CoreResult<crate::security::SecureChannel> {
        self.ensure_channel_inner(host_id, force_new, None).await
    }

    async fn ensure_channel_after(
        &self,
        host_id: &str,
        stale_channel_id: &str,
    ) -> CoreResult<crate::security::SecureChannel> {
        self.ensure_channel_inner(host_id, true, Some(stale_channel_id))
            .await
    }

    pub(super) async fn ensure_channel_inner(
        &self,
        host_id: &str,
        force_new: bool,
        stale_channel_id: Option<&str>,
    ) -> CoreResult<crate::security::SecureChannel> {
        // A live channel outlives the scoped authority (24h vs 60s), so every
        // command path refreshes the authority before reusing the channel. The
        // per-(session,host) cache makes a fresh call a cheap mutex read.
        #[cfg(test)]
        let legacy_http = self
            .legacy_http_queries
            .load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(test))]
        let legacy_http = false;
        if !legacy_http {
            self.deliver_authority(host_id).await?;
        }
        if !force_new && stale_channel_id.is_none() && !self.runtime.is_revoked() {
            // The cached channel is only reusable while the transport
            // generation that negotiated it is still current; an Access
            // restart replaces the connection and invalidates the channel even
            // though the Runtime still holds it.
            if let Some(connection) = self.connections.running(host_id) {
                if connection.channel_generation() == connection.generation() {
                    if let Some(channel) = self
                        .runtime
                        .channel(host_id)
                        .filter(|channel| !channel.rotation_required())
                    {
                        return Ok(channel);
                    }
                }
            }
        }
        self.diagnostics
            .record_stage("core", "handshake", "started", "none");
        #[cfg(test)]
        if self
            .legacy_http_queries
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            let config = self.require_config()?;
            let identity = self.device_identity()?;
            let access = self.access_client().await?;
            let expected = self.confirmed_host_fingerprint(host_id)?;
            let grant_id = self.confirmed_host_grant_id(host_id);
            return crate::runtime::channel::ensure_channel(
                &self.runtime,
                &access,
                &identity.key,
                host_id,
                &config.device_id,
                force_new,
                Some(&expected),
                grant_id.as_deref(),
            )
            .await;
        }
        // A managed session needs its Cloud-issued scoped authority staged on
        // the Host before the session proof and before any command can route.
        // Fail closed: a missing authority aborts channel establishment.
        self.deliver_authority(host_id).await?;
        let handshake = async {
            let config = self.require_config()?;
            let identity = self.device_identity()?;
            let access = self.access_client().await?;
            let expected = self.confirmed_host_fingerprint(host_id)?;
            // The grant identity is read once at handshake start and travels
            // inside the authenticated Noise hello; the Host checks it against
            // its own active snapshot. A legacy profile sends nothing.
            let grant_id = config.host_grant_id_for(host_id).map(str::to_owned);
            // Ordering: the authorized WebSocket subscription and receive-budget
            // readiness come first; pinned Noise then travels on the same
            // connection's query/reply lane.
            let (connection, ()) = self
                .ready_host_transport(
                    host_id,
                    self.cloud_transport().await?,
                    &Cancellation::new(),
                    |_| (),
                )
                .await
                .inspect_err(|error| {
                    self.diagnostics.record_stage(
                        error.source_layer(),
                        "ws_subscription",
                        "unavailable",
                        error.code(),
                    );
                })?;
            if let Some(stale) = stale_channel_id {
                ensure_channel_after_on(
                    &self.runtime,
                    &access,
                    &identity.key,
                    &connection,
                    host_id,
                    &config.device_id,
                    stale,
                    Some(&expected),
                    grant_id.as_deref(),
                )
                .await
            } else {
                ensure_channel_on(
                    &self.runtime,
                    &access,
                    &identity.key,
                    &connection,
                    host_id,
                    &config.device_id,
                    force_new,
                    Some(&expected),
                    grant_id.as_deref(),
                )
                .await
            }
        };
        let opened = match tokio::time::timeout(
            Duration::from_millis(crate::runtime::channel::HANDSHAKE_TIMEOUT_MS as u64),
            handshake,
        )
        .await
        {
            Err(_) | Ok(Err(CoreError::Timeout)) => Err(CoreError::Unavailable(
                "Host channel establishment timed out".into(),
            )),
            Ok(result) => result,
        };
        if opened.is_ok() {
            if let Some(connection) = self.connections.running(host_id) {
                connection.note_channel_generation(connection.generation());
            }
        }
        self.diagnostics.record_stage(
            opened
                .as_ref()
                .err()
                .map_or("core", CoreError::source_layer),
            "handshake",
            if opened.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
            opened.as_ref().err().map_or("none", CoreError::code),
        );
        self.settle(opened).await
    }

    pub(crate) async fn query(
        &self,
        host_id: &str,
        payload: RequestPayload,
    ) -> CoreResult<ResponsePayload> {
        let payload_label = Self::request_payload_name(&payload);
        let expected_session = self.cloud_session_id()?;
        let result = async {
            self.ensure_authorized_host(host_id)?;
            require_classified_payload(&payload)?;
            let config = self.require_config()?;
            let channel = self.ensure_channel(host_id, false).await?;
            require_payload_capability(&self.runtime, host_id, &payload, &self.diagnostics)?;
            let commands = self
                .command_service_for_session(expected_session.as_deref())
                .await?
                .with_outbound_envelope(self.outbound_envelope_bytes(host_id));
            match commands
                .query(host_id, &config.device_id, &channel, payload.clone())
                .await
            {
                Err(error)
                    if matches!(error, CoreError::ChannelMismatch)
                        || error.host_channel_replaced()
                        || error.device_authorization_lost() =>
                {
                    // A host reconnect discards its channels. Read-only queries
                    // may negotiate once more; control commands are never resent.
                    self.diagnostics.record_stage(
                        error.source_layer(),
                        "query_channel_recovery",
                        "retrying",
                        error.code(),
                    );
                    let fresh = self
                        .ensure_channel_after(host_id, channel.channel_id())
                        .await?;
                    require_payload_capability(
                        &self.runtime,
                        host_id,
                        &payload,
                        &self.diagnostics,
                    )?;
                    commands
                        .query(host_id, &config.device_id, &fresh, payload)
                        .await
                }
                other => other,
            }
        }
        .await;
        self.diagnostics.record_query(
            result
                .as_ref()
                .err()
                .map_or("core", CoreError::source_layer),
            "query",
            if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
            result.as_ref().err().map_or("none", CoreError::code),
            payload_label,
        );
        self.settle(result).await
    }

    /// Fixed, content-free name for a query payload. A failed query must be
    /// attributable to its purpose; the transport layer only sees encrypted
    /// bodies and cannot answer that.
    pub(super) fn request_payload_name(payload: &RequestPayload) -> &'static str {
        match payload.payload {
            Some(whalerein_proto::request_payload::Payload::ListSessions(_)) => "list_sessions",
            Some(whalerein_proto::request_payload::Payload::ListSources(_)) => "list_sources",
            Some(whalerein_proto::request_payload::Payload::GetRuntimeSnapshot(_)) => {
                "get_runtime_snapshot"
            }
            Some(whalerein_proto::request_payload::Payload::GetSession(_)) => "get_session",
            Some(whalerein_proto::request_payload::Payload::GetApproval(_)) => "get_approval",
            Some(whalerein_proto::request_payload::Payload::GetCommandResult(_)) => {
                "get_command_result"
            }
            Some(whalerein_proto::request_payload::Payload::SendMessage(_)) => "send_message",
            Some(whalerein_proto::request_payload::Payload::Interrupt(_)) => "interrupt",
            Some(whalerein_proto::request_payload::Payload::ResolveApproval(_)) => {
                "resolve_approval"
            }
            Some(whalerein_proto::request_payload::Payload::Ping(_)) => "ping",
            Some(whalerein_proto::request_payload::Payload::ListApprovals(_)) => "list_approvals",
            Some(whalerein_proto::request_payload::Payload::ReadHistory(_)) => "read_history",
            Some(whalerein_proto::request_payload::Payload::WatchSession(_)) => "watch_session",
            Some(whalerein_proto::request_payload::Payload::CheckVersions(_)) => "check_versions",
            Some(whalerein_proto::request_payload::Payload::UnwatchSession(_)) => "unwatch_session",
            Some(whalerein_proto::request_payload::Payload::ReadMessageReply(_)) => {
                "read_message_reply"
            }
            Some(whalerein_proto::request_payload::Payload::GetHostCapabilities(_)) => {
                "get_host_capabilities"
            }
            Some(whalerein_proto::request_payload::Payload::ListModels(_)) => "list_models",
            Some(whalerein_proto::request_payload::Payload::ReadSessionModel(_)) => {
                "read_session_model"
            }
            Some(whalerein_proto::request_payload::Payload::SelectSessionModel(_)) => {
                "select_session_model"
            }
            Some(whalerein_proto::request_payload::Payload::WaitSession(_)) => "wait_session",
            Some(whalerein_proto::request_payload::Payload::CancelSessionWait(_)) => {
                "cancel_session_wait"
            }
            Some(whalerein_proto::request_payload::Payload::ReadWaitState(_)) => "read_wait_state",
            Some(whalerein_proto::request_payload::Payload::CreateSession(_)) => "create_session",
            Some(whalerein_proto::request_payload::Payload::ReadPendingQueue(_)) => {
                "read_pending_queue"
            }
            Some(whalerein_proto::request_payload::Payload::UpdatePendingQueue(_)) => {
                "update_pending_queue"
            }
            Some(whalerein_proto::request_payload::Payload::ListQuestions(_)) => "list_questions",
            Some(whalerein_proto::request_payload::Payload::GetQuestion(_)) => "get_question",
            Some(whalerein_proto::request_payload::Payload::AnswerQuestion(_)) => "answer_question",
            Some(whalerein_proto::request_payload::Payload::CancelQuestion(_)) => "cancel_question",
            Some(whalerein_proto::request_payload::Payload::CancelQuestionAnswer(_)) => {
                "cancel_question_answer"
            }
            Some(whalerein_proto::request_payload::Payload::ForkSession(_)) => "fork_session",
            Some(whalerein_proto::request_payload::Payload::OpenAttachment(_)) => "open_attachment",
            None => "unspecified",
        }
    }

    pub(super) async fn control(
        &self,
        host_id: &str,
        payload: RequestPayload,
    ) -> CoreResult<CommandHandle> {
        self.control_with_id(host_id, payload, None).await
    }

    async fn control_with_id(
        &self,
        host_id: &str,
        payload: RequestPayload,
        command_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        self.control_with_identity(host_id, payload, command_id, None)
            .await
    }

    pub(super) async fn control_with_identity(
        &self,
        host_id: &str,
        payload: RequestPayload,
        command_id: Option<&str>,
        request_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        let expected_session = self.cloud_session_id()?;
        let submitted_ns = self.diagnostics.bench().now_ns();
        let result = async {
            require_classified_payload(&payload)?;
            let config = self.require_config()?;
            let channel = self.ensure_channel(host_id, false).await?;
            require_payload_capability(&self.runtime, host_id, &payload, &self.diagnostics)?;
            let commands = self
                .command_service_for_session(expected_session.as_deref())
                .await?
                .with_outbound_envelope(self.outbound_envelope_bytes(host_id))
                .with_host_fingerprint(Some(self.confirmed_host_fingerprint(host_id)?));
            let submitted = match (command_id, request_id) {
                (None, None) => {
                    commands
                        .control(host_id, &config.device_id, &channel, payload)
                        .await
                }
                (Some(id), None) => {
                    commands
                        .control_with_id(host_id, &config.device_id, &channel, payload, Some(id))
                        .await
                }
                (id, request_id) => {
                    commands
                        .control_with_identity(
                            host_id,
                            &config.device_id,
                            &channel,
                            payload,
                            id,
                            request_id,
                        )
                        .await
                }
            };
            match submitted {
                Ok(handle) => Ok(handle),
                Err(CoreError::StaleCommand {
                    request_id,
                    command_id,
                }) => {
                    self.recover_command(host_id, &request_id, &command_id)
                        .await
                }
                Err(error) => Err(error),
            }
        }
        .await;
        // A failed submission has no canonical request identity exposed here;
        // the receipt/dequeue path reports the failure. Do not invent a token.
        if let Ok(handle) = &result {
            // Admission and the authoritative receipt share the canonical
            // request identity. The admission stamp uses the boundary reading
            // captured before submission.
            self.emit_command(
                &handle.request_id,
                1,
                CommandStage::Admit,
                None,
                None,
                Some(submitted_ns),
            );
            self.emit_command(
                &handle.request_id,
                1,
                CommandStage::Receipt,
                None,
                None,
                None,
            );
        }
        self.settle(result).await
    }

    /// Emit one command-boundary fact under the canonical request token.
    fn emit_command(
        &self,
        request_id: &str,
        attempt: u64,
        stage: CommandStage,
        outcome: Option<CommandOutcome>,
        reason: Option<String>,
        ts: Option<u64>,
    ) {
        let bench = self.diagnostics.bench();
        if !bench.enabled() {
            return;
        }
        let event = BenchEvent::CoreCommand {
            request: bench.token(TokenDomain::Request, request_id),
            attempt,
            stage,
            outcome,
            reason,
        };
        match ts {
            Some(ts) => bench.emit_at(event, ts),
            None => bench.emit(event),
        }
    }

    /// List durable unfinished control identities. Payloads and credentials are excluded.
    pub fn pending_commands(&self) -> CoreResult<Vec<PendingCommand>> {
        self.require_config()?;
        Ok(self.cache()?.pending_commands()?)
    }

    /// Recover a previously submitted control without submitting it again.
    /// This also works after cancellation or reopening the same device profile.
    pub async fn recover_pending_command(&self, request_id: &str) -> CoreResult<CommandHandle> {
        let managed = self.cloud_session_id()?.is_some();
        let config = self.require_config()?;
        let pending = match self
            .pending_commands()?
            .into_iter()
            .find(|command| command.request_id == request_id)
        {
            Some(pending) => pending,
            None => return Err(CoreError::NotFound("pending command not found".into())),
        };
        if pending.host_id.is_empty()
            || pending.device_id != config.device_id
            || (!managed && pending.access_url != config.access_url)
        {
            return Err(CoreError::Conflict(
                "command recovery identity is unavailable for this profile".into(),
            ));
        }
        if !crate::pairing::fingerprints_match(
            &pending.host_fingerprint,
            &self.confirmed_host_fingerprint(&pending.host_id)?,
        ) {
            return Err(CoreError::Conflict(
                "command belongs to a different confirmed Host identity".into(),
            ));
        }
        let access = self.access_client().await?;
        let read = match self.connections.running(&pending.host_id) {
            Some(connection) => {
                let deadline = tokio::time::Instant::now() + access.request_timeout();
                match connection.wait_request_lane(deadline).await {
                    Ok(lane) => lane.read(&pending.request_id).await,
                    Err(error) => Err(error),
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            None => access.get_request(&pending.request_id).await,
            #[cfg(not(any(test, feature = "test-support")))]
            None => Err(crate::access::http::AccessError::transport(
                "the host request lane is not ready",
            )),
        };
        match read {
            Ok(state) => {
                if state.request_id != pending.request_id
                    || state.host_id != pending.host_id
                    || state.device_id != pending.device_id
                    || state.command_id != pending.command_id
                {
                    return Err(CoreError::Security(
                        "command recovery response identity mismatch".into(),
                    ));
                }
                // Access stores an opaque status copy. A contradictory negative
                // copy cannot override the authenticated Host command journal;
                // query the original command on a fresh channel below.
            }
            // No Access copy at all, or one whose request TTL has passed:
            // the durable Host journal is still authoritative for a command
            // that may have executed. Do not discard recoverable work just
            // because the control-plane row expired.
            Err(error)
                if error.status == Some(404)
                    || error.code == Some(whalerein_proto::ErrorCode::Expired) => {}
            Err(error) => return self.settle(Err(error.into())).await,
        }
        let result = self
            .recover_command(&pending.host_id, &pending.request_id, &pending.command_id)
            .await;
        self.settle(result).await
    }

    pub(super) fn uncertain_recovery_error(&self, error: CoreError) -> CoreError {
        self.diagnostics.record_stage(
            error.source_layer(),
            "command_result_recovery",
            "unavailable",
            error.code(),
        );
        match error {
            // Preserve integrity warnings and actionable terminal outcomes;
            // they do not assert the command failed. Authority closure and
            // re-auth outcomes stay terminal like Revoked so the caller can
            // re-authenticate instead of seeing an unknown command result.
            CoreError::FingerprintMismatch { .. }
            | CoreError::Security(_)
            | CoreError::Revoked
            | CoreError::RevokedRetentionUnverified
            | CoreError::AuthenticationRequired
            | CoreError::AuthorizationExpired
            | CoreError::AuthorityClosed(_) => error,
            _ => CoreError::UnknownResult,
        }
    }

    /// After a reconnect, recover the terminal command result over a new
    /// channel using the encrypted `GetCommandResult` query.
    pub(super) async fn recover_command(
        &self,
        host_id: &str,
        request_id: &str,
        command_id: &str,
    ) -> CoreResult<CommandHandle> {
        let expected_session = self.cloud_session_id()?;
        self.diagnostics
            .record_stage("host", "command_result_recovery", "started", "none");
        let config = self.require_config()?;
        let mut channel = self
            .ensure_channel(host_id, true)
            .await
            .map_err(|error| self.uncertain_recovery_error(error))?;
        let commands = self
            .command_service_for_session(expected_session.as_deref())
            .await?;
        for attempt in 0..10u32 {
            match commands
                .get_command_result(host_id, &config.device_id, &channel, command_id)
                .await
            {
                Ok(result) => {
                    self.emit_command(
                        request_id,
                        attempt as u64 + 1,
                        CommandStage::Recover,
                        Some(CommandOutcome::Ok),
                        None,
                        None,
                    );
                    return commands.handle_from_command_result(request_id, command_id, &result);
                }
                Err(CoreError::UnknownResult) if attempt < 9 => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(error)
                    if attempt < 9
                        && (matches!(error, CoreError::ChannelMismatch)
                            || error.device_authorization_lost()) =>
                {
                    channel = self
                        .ensure_channel_after(host_id, channel.channel_id())
                        .await
                        .map_err(|error| self.uncertain_recovery_error(error))?;
                }
                Err(error) => {
                    self.emit_command(
                        request_id,
                        attempt as u64 + 1,
                        CommandStage::Recover,
                        Some(if matches!(error, CoreError::Timeout) {
                            CommandOutcome::Timeout
                        } else {
                            CommandOutcome::Error
                        }),
                        Some(error.code().to_owned()),
                        None,
                    );
                    return Err(self.uncertain_recovery_error(error));
                }
            }
        }
        self.emit_command(
            request_id,
            10,
            CommandStage::Recover,
            Some(CommandOutcome::Timeout),
            None,
            None,
        );
        Err(CoreError::UnknownResult)
    }

    // -----------------------------------------------------------------
    // Pairing
    // -----------------------------------------------------------------

    /// Observe the source queue without caching its contents.
    pub async fn pending_queue(&self, key: &SessionKey) -> CoreResult<PendingQueue> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ReadPendingQueue(
                        whalerein_proto::ReadPendingQueue {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::PendingQueue(queue))
                if queue.session_id == session_id =>
            {
                Ok(queue.into())
            }
            _ => Err(CoreError::Internal("invalid pending queue response".into())),
        }
    }

    /// Apply one source-owned queued item action. A separate read refreshes the view.
    pub async fn update_pending_queue(
        &self,
        key: &SessionKey,
        item_id: &str,
        action: PendingQueueAction,
        text: &str,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::UpdatePendingQueue(
                            whalerein_proto::UpdatePendingQueue {
                                session_id: session_id.to_owned(),
                                item_id: item_id.to_owned(),
                                action: whalerein_proto::QueueAction::from(action) as i32,
                                text: text.to_owned(),
                            },
                        ),
                    ),
                },
            )
            .await?;
        if handle.status != OnlineStatus::HostAccepted {
            return Ok(handle);
        }
        self.await_command_terminal(host, handle).await
    }

    #[cfg(test)]
    pub async fn send_message(&self, key: &SessionKey, text: &str) -> CoreResult<CommandHandle> {
        self.send_message_with_delivery(key, text, DeliveryMode::EnqueueAfterRun)
            .await
    }

    #[cfg(test)]
    pub async fn send_message_with_delivery(
        &self,
        key: &SessionKey,
        text: &str,
        mode: DeliveryMode,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        // A non-default delivery mode is a source capability. Reject one the
        // Host does not advertise before any command is submitted; an empty
        // advertisement is a legacy Host and keeps the old pass-through path.
        if matches!(mode, DeliveryMode::StartIfIdle | DeliveryMode::Steer) {
            // Read the Source's current advertisement rather than the cached
            // session summary, which may predate this Host build.
            let list = self.sessions(host).await?;
            if let Some(capabilities) = list
                .sessions
                .iter()
                .find(|session| session.session_id == session_id)
                .and_then(|session| session.source_capabilities.as_ref())
            {
                if !capabilities.delivery_modes.is_empty()
                    && !capabilities
                        .delivery_modes
                        .iter()
                        .any(|advertised| advertised == mode.as_str_name())
                {
                    return Err(CoreError::Unsupported);
                }
            }
        }
        let cache = self.cache()?;
        let digest = cache.send_intent_digest(text);
        // A blind resend after an unknown observation is recovered instead of
        // being submitted as a second user message. Once a send resolves, the
        // intent is removed and identical text is a new message again.
        if let Some(retained) = cache.unresolved_send_intent(host, session_id, &digest)? {
            match self.recover_pending_command(&retained).await {
                Ok(handle) => {
                    if handle.status == OnlineStatus::HostAccepted
                        || handle.status == OnlineStatus::Received
                    {
                        let request_id = handle.request_id.clone();
                        let command_id = handle.command_id.clone();
                        return self
                            .observe_send_terminal(
                                host, session_id, &digest, request_id, command_id, handle,
                            )
                            .await;
                    }
                    cache.resolve_send_intent(host, session_id, &digest)?;
                    return Ok(handle);
                }
                Err(CoreError::NotFound(_)) => {
                    // The original command is gone; a fresh send cannot
                    // duplicate a message the Host no longer has.
                    cache.resolve_send_intent(host, session_id, &digest)?;
                }
                Err(error) => return Err(error),
            }
        }
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
                        SendMessage {
                            session_id: session_id.to_owned(),
                            text: text.to_owned(),
                            delivery_mode: whalerein_proto::DeliveryMode::from(mode) as i32,
                            images: Vec::new(),
                        },
                    )),
                },
            )
            .await?;
        if handle.status != OnlineStatus::HostAccepted {
            cache.resolve_send_intent(host, session_id, &digest)?;
            return Ok(handle);
        }
        let request_id = handle.request_id.clone();
        let command_id = handle.command_id.clone();
        self.observe_send_terminal(host, session_id, &digest, request_id, command_id, handle)
            .await
    }

    /// Follow an accepted send to a terminal receipt. An unknown observation
    /// keeps the command identity (and an idempotency record) instead of
    /// inviting a resend that would duplicate the user message.
    #[cfg(test)]
    async fn observe_send_terminal(
        &self,
        host_id: &str,
        session_id: &str,
        digest: &str,
        request_id: String,
        command_id: String,
        handle: CommandHandle,
    ) -> CoreResult<CommandHandle> {
        let result = self.await_command_terminal(host_id, handle).await;
        let cache = self.cache()?;
        match result {
            Ok(handle) => {
                cache.resolve_send_intent(host_id, session_id, digest)?;
                Ok(handle)
            }
            Err(CoreError::Timeout) => {
                // The accepted command may still deliver. Report unknown and
                // retain its identity so the retry recovers it.
                let _ =
                    cache.record_send_intent(host_id, session_id, digest, &request_id, &command_id);
                Err(CoreError::UnknownResult)
            }
            Err(CoreError::UnknownResult) => {
                let _ =
                    cache.record_send_intent(host_id, session_id, digest, &request_id, &command_id);
                Err(CoreError::UnknownResult)
            }
            Err(error) => {
                // A definitive rejection cannot create a message.
                let _ = cache.resolve_send_intent(host_id, session_id, digest);
                Err(error)
            }
        }
    }

    /// Convert `host_accepted` into a confirmed terminal result by asking the
    /// host for the command result over the current channel.
    pub(super) async fn await_command_terminal(
        &self,
        host_id: &str,
        handle: CommandHandle,
    ) -> CoreResult<CommandHandle> {
        let request_id = handle.request_id.clone();
        let terminal_ns = self.diagnostics.bench().now_ns();
        let expected_session = self.cloud_session_id()?;
        let config = self.require_config()?;
        let channel = self
            .ensure_channel(host_id, false)
            .await
            .map_err(|error| self.uncertain_recovery_error(error))?;
        let commands = self
            .command_service_for_session(expected_session.as_deref())
            .await?;
        // Renewal of the original request R lives in commands, together with
        // the result polling it protects.
        let result = commands
            .await_command_result(
                host_id,
                &config.device_id,
                &channel,
                &handle.request_id,
                &handle.command_id,
            )
            .await;
        let result = match result {
            Err(error)
                if matches!(error, CoreError::ChannelMismatch)
                    || error.device_authorization_lost() =>
            {
                self.recover_command(host_id, &handle.request_id, &handle.command_id)
                    .await
            }
            other => other,
        };
        match &result {
            Ok(_) => self.emit_command(
                &request_id,
                1,
                CommandStage::Terminal,
                Some(CommandOutcome::Ok),
                None,
                Some(terminal_ns),
            ),
            Err(error) => self.emit_command(
                &request_id,
                1,
                CommandStage::Terminal,
                Some(if matches!(error, CoreError::Timeout) {
                    CommandOutcome::Timeout
                } else if matches!(error, CoreError::UnknownResult) {
                    CommandOutcome::Late
                } else {
                    CommandOutcome::Error
                }),
                Some(error.code().to_owned()),
                Some(terminal_ns),
            ),
        }
        self.settle(result).await
    }

    /// Resolve the authorized Host that owns an approval identity.
    ///
    /// An explicit `--host` always wins; a single authorized Host is
    /// unambiguous; several authorized Hosts produce a bounded, actionable
    /// conflict instead of guessing. The approval identity is Host-scoped and
    /// is never probed across Hosts.
    #[cfg(test)]
    pub async fn approval_host(&self, explicit_host: Option<&str>) -> CoreResult<String> {
        if let Some(host) = explicit_host {
            return self.live_authorized_host(host).await;
        }
        let hosts = self.hosts().await?;
        self.approval_host_from(&hosts)
    }

    #[cfg(test)]
    fn approval_host_from(&self, hosts: &[HostInfo]) -> CoreResult<String> {
        match hosts {
            [host] => Ok(host.host_id.clone()),
            [] => Err(CoreError::NotFound("no authorized Host".into())),
            _ => Err(CoreError::Conflict(format!(
                "approval is Host-scoped and multiple Hosts are authorized ({}); specify a Host with --host",
                bounded_approval_host_candidates(hosts)
            ))),
        }
    }

    /// Read one approval's live or terminal state. The read path is the same
    /// Host-scoped identity used by approve/reject; it never guesses between
    /// several authorized Hosts.
    pub async fn get_approval(&self, host_id: &str, approval_id: &str) -> CoreResult<ApprovalInfo> {
        if approval_id.is_empty() {
            return Err(CoreError::InvalidInput("approval identity missing".into()));
        }
        self.ensure_authorized_host(host_id)?;
        let host = host_id;
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::GetApproval(
                        GetApproval {
                            approval_id: approval_id.to_owned(),
                        },
                    )),
                },
            )
            .await
            .map_err(|error| match error {
                CoreError::Host {
                    code: Some(whalerein_proto::ErrorCode::NotFound),
                    ..
                } => CoreError::NotFound("approval not found".into()),
                other => other,
            })?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::Approval(approval))
                if approval.approval_id == approval_id =>
            {
                Ok(ApprovalInfo::from(approval))
            }
            Some(whalerein_proto::response_payload::Payload::Approval(_)) => Err(
                CoreError::Internal("approval response identity mismatch".into()),
            ),
            _ => Err(CoreError::Internal("unexpected approval response".into())),
        }
    }

    /// List the host's pending approvals, optionally scoped to one session.
    /// An explicit `--host` scope wins; otherwise the session identifies the
    /// Host (and stays ambiguous when the session exists on several Hosts).
    /// This is the read half of the approval path; approve/reject remain
    /// encrypted control commands.
    pub async fn list_approvals(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> CoreResult<Vec<ApprovalInfo>> {
        self.ensure_authorized_host(host_id)?;
        let host = host_id;
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ListApprovals(
                        whalerein_proto::ListApprovals {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::ApprovalList(list)) => {
                Ok(list.approvals.into_iter().map(ApprovalInfo::from).collect())
            }
            _ => Err(CoreError::Internal(
                "unexpected approval list response".into(),
            )),
        }
    }

    pub async fn list_questions(
        &self,
        key: &SessionKey,
        cursor: &str,
    ) -> CoreResult<QuestionPageInfo> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::ListQuestions(
                        whalerein_proto::ListQuestions {
                            session_id: session_id.to_owned(),
                            cursor: cursor.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::QuestionPage(page)) => {
                if page
                    .batches
                    .iter()
                    .any(|batch| batch.session_id != session_id)
                {
                    return Err(CoreError::Internal(
                        "question response scope mismatch".into(),
                    ));
                }
                let encoded_bytes = prost::Message::encoded_len(&page);
                Ok(QuestionPageInfo {
                    batches: page.batches.into_iter().map(Into::into).collect(),
                    next_cursor: page.next_cursor,
                    stamp: page.stamp.map(Into::into),
                    complete: page.complete,
                    encoded_bytes,
                })
            }
            _ => Err(CoreError::Internal(
                "unexpected question list response".into(),
            )),
        }
    }

    /// Read one authoritative question page. One-shot callers share this
    /// reader with automatic observation; neither acquires a native claim.
    pub async fn read_questions(
        &self,
        key: &SessionKey,
        cursor: &str,
    ) -> CoreResult<QuestionPageInfo> {
        self.list_questions(key, cursor).await
    }

    /// Read one authoritative question batch through the shared reader.
    pub async fn read_question(
        &self,
        key: &SessionKey,
        batch_id: &str,
    ) -> CoreResult<QuestionBatchInfo> {
        self.get_question(key, batch_id).await
    }

    pub async fn get_question(
        &self,
        key: &SessionKey,
        batch_id: &str,
    ) -> CoreResult<QuestionBatchInfo> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::GetQuestion(
                        whalerein_proto::GetQuestion {
                            session_id: session_id.to_owned(),
                            batch_id: batch_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::QuestionBatch(batch))
                if batch.session_id == session_id && batch.batch_id == batch_id =>
            {
                Ok(batch.into())
            }
            _ => Err(CoreError::Internal("unexpected question response".into())),
        }
    }

    pub async fn answer_question(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        answers: Vec<QuestionAnswer>,
    ) -> CoreResult<CommandHandle> {
        self.answer_question_with_id(key, batch, answers, None)
            .await
    }

    /// Recover a previously submitted question answer by its stable command id
    /// without reading the question batch again or replaying the command.
    ///
    /// Returns `Ok(None)` only when the Host journal proves no command with
    /// that identity exists, so a caller with a fresh `--command-id` can fall
    /// through to the normal guarded read/validate/submit path. A found command
    /// that is still unsettled returns `UnknownResult` (never `None`), so the
    /// caller does not resubmit blindly.
    ///
    /// A recovered answer is attributed to `key.session_id` only when this
    /// profile recorded that command as an answer for the same session. The
    /// durable response carries the batch id but no session identity (Host
    /// batch ids are session-derived but opaque to Core, and a settled batch
    /// may no longer be readable), so a caller-supplied batch id cannot prove
    /// the session. A locally recorded answer for another session is refused
    /// with `Conflict`, as is a locally recorded non-answer lifecycle command
    /// even while its Host row is pending, and a Host-proven durable non-answer
    /// outcome. A pending command with neither local proof nor a Host-proven
    /// outcome, or an answer with no local session binding (for example one
    /// originated by another profile), returns `UnknownResult` instead of being
    /// attributed by batch id alone.
    pub async fn recover_answer_command(
        &self,
        key: &SessionKey,
        command_id: &str,
    ) -> CoreResult<Option<CommandHandle>> {
        self.authorized_session(key)?;
        if command_id.is_empty() {
            return Err(CoreError::InvalidInput(
                "command identity is required".into(),
            ));
        }
        let host = key.host_id.as_str();
        let config = self.require_config()?;
        let expected_session = self.cloud_session_id()?;
        let commands = self
            .command_service_for_session(expected_session.as_deref())
            .await?;
        let cache = self.cache()?;
        let local_request_id = cache.request_id_for_command(command_id)?;
        let local_identity = match &local_request_id {
            Some(request_id) => cache.command_identity(request_id)?,
            None => None,
        };
        let local_session = local_identity.as_ref().and_then(|(kind, session)| {
            (kind.is_empty() && !session.is_empty()).then_some(session.as_str())
        });
        // A command this profile recorded as a non-answer lifecycle operation
        // (create/fork) can never be recovered through the answer entry point,
        // even while its Host journal row is pending and recovery cannot yet
        // classify the durable outcome. Refuse locally before any Host I/O.
        if local_identity
            .as_ref()
            .is_some_and(|(kind, _)| !kind.is_empty())
        {
            return Err(CoreError::Conflict(
                "recovered command is not a question answer".into(),
            ));
        }
        // A command this profile recorded as an answer for a different session
        // must never be recovered through this session's key, even when the
        // caller passes a matching batch id. Refuse before any Host I/O.
        if let Some(session) = local_session {
            if session != key.session_id {
                return Err(CoreError::Conflict(
                    "recovered answer belongs to another session".into(),
                ));
            }
        }
        // Project onto the original local request identity when one is known;
        // a command originated elsewhere has no local row, so its durable
        // command id is the stable projection key. Such a handle is still
        // checked for a local answer session binding below.
        let request_id = local_request_id.unwrap_or_else(|| command_id.to_owned());
        let mut channel = self.ensure_channel(host, false).await?;
        let recovered = match commands
            .recover_command_by_id(
                host,
                &config.device_id,
                &channel,
                &request_id,
                command_id,
                false,
            )
            .await
        {
            Err(CoreError::StaleCommand { .. }) => {
                let stale_channel_id = channel.channel_id().to_owned();
                channel = self.ensure_channel_after(host, &stale_channel_id).await?;
                commands
                    .recover_command_by_id(
                        host,
                        &config.device_id,
                        &channel,
                        &request_id,
                        command_id,
                        false,
                    )
                    .await?
            }
            other => other?,
        };
        match recovered {
            RecoveredCommand::Outcome(handle) => {
                // This entry point recovers answer handles by command id; a
                // durable non-answer command must never surface through it.
                if handle.question_receipt.is_none() {
                    return Err(CoreError::Conflict(
                        "recovered command is not a question answer".into(),
                    ));
                }
                if local_session != Some(key.session_id.as_str()) {
                    // The Host found a durable answer handle, whose batch id
                    // matches whatever batch the caller supplied, but this
                    // profile cannot prove it belongs to `key.session_id`.
                    return Err(CoreError::UnknownResult);
                }
                Ok(Some(*handle))
            }
            RecoveredCommand::NotFound => Ok(None),
            RecoveredCommand::Pending => Err(CoreError::UnknownResult),
        }
    }

    /// A caller-supplied command ID allows a different client to explicitly
    /// cancel the accepted open answer without exposing its content.
    pub async fn answer_question_with_id(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        answers: Vec<QuestionAnswer>,
        command_id: Option<&str>,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        if batch.session_id != key.session_id {
            return Err(CoreError::Conflict(
                "question batch belongs to another session".into(),
            ));
        }
        let phase = batch
            .phase_value()
            .filter(|phase| phase.is_answerable())
            .ok_or_else(|| CoreError::InvalidInput("question phase is not answerable".into()))?;
        if batch.content_unavailable {
            return Err(CoreError::payload_too_large(
                "Question detail exceeds the transport budget.",
            ));
        }
        if !batch.answerable || batch.source_epoch.is_empty() || batch.digest.len() != 32 {
            return Err(CoreError::InvalidInput(
                "question guard is unavailable".into(),
            ));
        }
        let host = key.host_id.as_str();
        // A caller-supplied command id can identify a durable command admitted
        // under an earlier request id. When this profile already recorded that
        // identity, a recovered Succeeded receipt can legitimately carry the
        // phase produced by the original attempt even though the re-read batch
        // has advanced since then.
        let retrying = match command_id {
            Some(id) => self.cache()?.request_id_for_command(id)?.is_some(),
            None => false,
        };
        let handle = self
            .control_with_id(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::AnswerQuestion(
                        whalerein_proto::AnswerQuestion {
                            session_id: batch.session_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            source_epoch: batch.source_epoch.clone(),
                            expected_version: batch.version,
                            expected_digest: batch.digest.clone(),
                            expected_phase: wire_question_phase(phase),
                            answers: answers
                                .into_iter()
                                .map(|answer| whalerein_proto::QuestionAnswerItem {
                                    id: answer.id,
                                    selected: answer.selected,
                                    custom: answer.custom,
                                })
                                .collect(),
                        },
                    )),
                },
                command_id,
            )
            .await?;
        let handle = if handle.status == OnlineStatus::HostAccepted {
            self.await_command_terminal(host, handle).await?
        } else {
            handle
        };
        if handle.status == OnlineStatus::Succeeded {
            let expected_receipt_phase = phase.receipt_phase();
            if !handle.question_receipt.as_ref().is_some_and(|receipt| {
                receipt.batch_id == batch.batch_id
                    && (receipt.phase == expected_receipt_phase
                        || (retrying
                            && matches!(
                                receipt.phase.as_str(),
                                "QUESTION_SETTLED" | "QUESTION_REPLY_QUEUED"
                            )))
            }) {
                return Err(CoreError::UnknownResult);
            }
        }
        Ok(handle)
    }

    /// Cancels an open pending question batch on the Host, notifying the Agent
    /// that the user dismissed the prompt.
    pub async fn cancel_question(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
    ) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        if batch.session_id != key.session_id {
            return Err(CoreError::Conflict(
                "question batch belongs to another session".into(),
            ));
        }
        if batch.phase_value() != Some(QuestionPhase::Open) {
            return Err(CoreError::Unsupported);
        }
        if !batch.answerable || batch.source_epoch.is_empty() || batch.digest.len() != 32 {
            return Err(CoreError::InvalidInput(
                "question guard is unavailable".into(),
            ));
        }
        let host = key.host_id.as_str();
        let handle = self
            .control_with_id(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::CancelQuestion(
                        whalerein_proto::CancelQuestion {
                            session_id: batch.session_id.clone(),
                            batch_id: batch.batch_id.clone(),
                            source_epoch: batch.source_epoch.clone(),
                            expected_version: batch.version,
                            expected_digest: batch.digest.clone(),
                        },
                    )),
                },
                None,
            )
            .await?;
        if handle.status == OnlineStatus::HostAccepted {
            self.await_command_terminal(host, handle).await
        } else {
            Ok(handle)
        }
    }

    /// Requests cancellation of an in-flight open answer owned by this device.
    /// `false` does not establish the answer's outcome: it may have completed
    /// already or not yet reached the Host. Recover its command result instead.
    pub async fn cancel_question_answer(
        &self,
        key: &SessionKey,
        command_id: &str,
    ) -> CoreResult<bool> {
        self.authorized_session(key)?;
        if command_id.is_empty() {
            return Err(CoreError::InvalidInput(
                "session and command are required".into(),
            ));
        }
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let response = self
            .query(
                host,
                RequestPayload {
                    payload: Some(
                        whalerein_proto::request_payload::Payload::CancelQuestionAnswer(
                            whalerein_proto::CancelQuestionAnswer {
                                session_id: session_id.to_owned(),
                                command_id: command_id.to_owned(),
                            },
                        ),
                    ),
                },
            )
            .await?;
        match response.payload {
            Some(whalerein_proto::response_payload::Payload::QuestionCancelReceipt(result)) => {
                Ok(result.cancellation_requested)
            }
            _ => Err(CoreError::Internal(
                "unexpected question cancellation response".into(),
            )),
        }
    }

    pub async fn approve(
        &self,
        host_id: &str,
        approval_id: &str,
        expected_digest: &[u8],
        expected_version: i64,
    ) -> CoreResult<CommandHandle> {
        self.resolve_approval(
            host_id,
            approval_id,
            ApprovalDecision::Approve,
            expected_digest,
            expected_version,
        )
        .await
    }

    pub async fn reject(
        &self,
        host_id: &str,
        approval_id: &str,
        expected_digest: &[u8],
        expected_version: i64,
    ) -> CoreResult<CommandHandle> {
        self.resolve_approval(
            host_id,
            approval_id,
            ApprovalDecision::Reject,
            expected_digest,
            expected_version,
        )
        .await
    }

    async fn resolve_approval(
        &self,
        host_id: &str,
        approval_id: &str,
        decision: ApprovalDecision,
        expected_digest: &[u8],
        expected_version: i64,
    ) -> CoreResult<CommandHandle> {
        self.ensure_authorized_host(host_id)?;
        self.ensure_routing_version(host_id).await?;
        // Approvals are addressed by public instance and session ids. Re-read
        // the live approval and verify the public v2 digest against the
        // reviewed facts before any decision is dispatched.
        let current = match self.get_approval(host_id, approval_id).await {
            Ok(current) => current,
            // A route may have been replaced since the card was read.
            // Treat a missing live target as a refusal, before submitting
            // a decision that could be mistaken for an uncertain command.
            Err(error) if error.code() == "not_found" => {
                return Err(CoreError::Host {
                    code: Some(whalerein_proto::ErrorCode::ApprovalUnavailable),
                    message: "approval is unavailable on this Host".into(),
                });
            }
            Err(error) => return Err(error),
        };
        if current.instance_id.is_empty() {
            return Err(CoreError::ProtocolIncompatible);
        }
        let catalog = self.list_sources(host_id).await?;
        match catalog.instance(&current.instance_id) {
            Some(instance) if instance.eligible() => {}
            _ => {
                return Err(CoreError::InstanceUnavailable {
                    instance_id: current.instance_id.clone(),
                })
            }
        }
        if current.version != expected_version {
            return Err(CoreError::Host {
                code: Some(whalerein_proto::ErrorCode::ApprovalVersionMismatch),
                message: "approval version changed; refresh before deciding".into(),
            });
        }
        let public_digest = crate::security::approval_digest(
            &current.approval_id,
            &current.session_id,
            &current.tool_name,
            &current.call_id,
            &current.reason,
            &current.review_action,
            &current.review_target,
            &current.review_impact,
            &current.review_availability,
            current.version,
            current.expires_at_unix_ms,
        );
        if current.digest != public_digest || expected_digest != public_digest {
            return Err(CoreError::ApprovalDigestMismatch);
        }
        self.control(
            host_id,
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::ResolveApproval(
                    ResolveApproval {
                        approval_id: approval_id.to_owned(),
                        decision: decision as i32,
                        expected_digest: expected_digest.to_vec(),
                        expected_version,
                    },
                )),
            },
        )
        .await
    }

    pub async fn interrupt(&self, key: &SessionKey) -> CoreResult<CommandHandle> {
        self.authorized_session(key)?;
        let host = key.host_id.as_str();
        let session_id = key.session_id.as_str();
        let handle = self
            .control(
                host,
                RequestPayload {
                    payload: Some(whalerein_proto::request_payload::Payload::Interrupt(
                        Interrupt {
                            session_id: session_id.to_owned(),
                        },
                    )),
                },
            )
            .await?;
        // Acceptance is not proof that the Agent stopped. Follow the accepted
        // command to its terminal receipt exactly as send does, so a slow Host
        // cannot make the client report success for an unconfirmed stop.
        let handle = if matches!(
            handle.status,
            OnlineStatus::HostAccepted | OnlineStatus::Received
        ) {
            match self.await_command_terminal(host, handle).await {
                Ok(handle) => handle,
                // An accepted stop whose terminal result cannot be read may
                // still have happened; it is unknown, never a success.
                Err(CoreError::Timeout) => return Err(CoreError::UnknownResult),
                Err(error) => return Err(error),
            }
        } else {
            handle
        };
        match handle.status {
            OnlineStatus::Succeeded => Ok(handle),
            // A terminal unknown/failed/rejected interrupt never confirms the
            // stop. Keep the command identity recoverable and report it.
            OnlineStatus::Unknown | OnlineStatus::HostAccepted | OnlineStatus::Received => {
                Err(CoreError::UnknownResult)
            }
            OnlineStatus::Failed | OnlineStatus::Rejected => Err(CoreError::HostRejected),
            OnlineStatus::HostOffline => Err(CoreError::HostOffline),
        }
    }

    /// Decode an approval event payload's base64 digest for CLI comparison.
    #[allow(clippy::too_many_arguments)]
    pub fn approval_digest_hex(
        &self,
        approval_id: &str,
        session_id: &str,
        tool_name: &str,
        call_id: &str,
        reason: &str,
        review_action: &str,
        review_target: &str,
        review_impact: &str,
        review_availability: &str,
        version: i64,
        expires_at_unix_ms: i64,
    ) -> String {
        hex::encode(crate::security::approval_digest(
            approval_id,
            session_id,
            tool_name,
            call_id,
            reason,
            review_action,
            review_target,
            review_impact,
            review_availability,
            version,
            expires_at_unix_ms,
        ))
    }

    /// Public routed-approval digest over Hub-issued approval and session ids.
    ///
    /// Clients compute this from the displayed facts to verify a routed
    /// approval. It is deliberately a different value from the legacy
    /// reviewed-facts digest; the Host keeps the native guard separate.
    /// Public routed-approval digest over Hub-issued approval and session ids.
    ///
    /// The displayed review facts are part of the canonical value, so a
    /// changed target or impact invalidates a decision made after review.
    #[allow(clippy::too_many_arguments)]
    pub fn approval_digest_v2_hex(
        &self,
        approval_id: &str,
        session_id: &str,
        tool_name: &str,
        call_id: &str,
        reason: &str,
        review_action: &str,
        review_target: &str,
        review_impact: &str,
        review_availability: &str,
        version: i64,
        expires_at_unix_ms: i64,
    ) -> String {
        hex::encode(crate::security::approval_digest(
            approval_id,
            session_id,
            tool_name,
            call_id,
            reason,
            review_action,
            review_target,
            review_impact,
            review_availability,
            version,
            expires_at_unix_ms,
        ))
    }
}

/// Deny an operation this client has not classified before any dispatch.
///
/// New routed operations are added to the classification set explicitly. An
/// empty payload is the only representable unclassified request, and it must
/// never reach a Host.
fn require_classified_payload(payload: &RequestPayload) -> CoreResult<()> {
    if payload.payload.is_none() {
        return Err(CoreError::Unsupported);
    }
    Ok(())
}
