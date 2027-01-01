//! Pairing, Host connections, revocation and authorization settlement.

use super::*;

impl Core {
    /// Report what one invitation would do before any connection is attempted.
    ///
    /// This is the mobile/CLI scan preflight: it parses the link, canonicalizes
    /// the origin and reads only the already-loaded profile to name an origin
    /// conflict. It never creates instance state, reads a secret or contacts
    /// Access, so a shell can call it while merely previewing a camera scan.
    pub fn pairing_preflight(&self, uri: &str) -> CoreResult<InvitationPreflight> {
        // Mirror the pairing guard: a configured Cloud instance never reports a
        // self-hosted origin conflict. A profile without an instance TOML (the
        // headless/test path) is otherwise treated as pairing-capable, exactly
        // as `connect_standalone` does.
        let bound = match self
            .instance
            .as_ref()
            .map(|instance| instance.configuration.service)
        {
            Some(ClientService::WhaleReinCloud) => None,
            _ => self.current_config().map(|config| config.access_url),
        };
        crate::pairing::invitation_preflight(uri, bound.as_deref())
    }

    pub(super) async fn adopt_cloud_route(
        &self,
        access: &AccessClient,
        expected: &PersistedConfig,
        target: Option<&str>,
    ) -> CoreResult<()> {
        let hosts = access.list_hosts().await?;
        let confirmed = hosts.iter().any(|host| {
            target.is_none_or(|target| host.host_id == target)
                && (if host.host_id == expected.host_id {
                    expected.host_fingerprint.as_ref()
                } else {
                    expected.host_fingerprints.get(&host.host_id)
                })
                .is_some_and(|pin| crate::pairing::fingerprints_match(pin, &host.fingerprint))
        });
        if !confirmed {
            return Err(CoreError::Unavailable(
                "No pinned Host grant is available on the current route".into(),
            ));
        }
        let _admission = crate::security::device::ProfileLock::acquire_admission_async(
            &self.options.data_dir,
            std::time::Instant::now() + Duration::from_secs(5),
        )
        .await
        .map_err(|_| CoreError::Unavailable("profile admission lock unavailable".into()))?;
        if access.cloud_session_current(Some(&expected.device_id))? != Some(true) {
            return Err(CoreError::AuthenticationRequired);
        }
        // Load, compare, save and publish under the same config lock that
        // `refresh_cloud_host_route` holds, so a concurrent route patch is never
        // overwritten by this stale whole-config copy.
        let mut guard = self.config.write().expect("config lock");
        let mut latest = self.config_store().load()?.ok_or(CoreError::NotPaired)?;
        let origin = access.base_url().as_str();
        if latest == *expected {
            latest.access_url = origin.into();
            latest.ws_url = None;
            self.config_store().save(&latest)?;
        } else if latest.device_id != expected.device_id
            || !crate::api::config::same_access_origin(&latest.access_url, origin)
        {
            return Err(CoreError::Conflict(
                "the active regional route changed".into(),
            ));
        }
        *guard = Some(latest);
        drop(guard);
        self.runtime.disconnect_cloud_session();
        Ok(())
    }

    fn verify_access_generation(&self, access: &AccessClient) -> CoreResult<()> {
        let config = self.config_store().load()?.ok_or(CoreError::NotPaired)?;
        let current = match access.cloud_session_current(Some(&config.device_id))? {
            Some(current) => current,
            None => {
                let token = load_device_token(&self.options.secrets, &config.device_id)?
                    .ok_or(CoreError::NotPaired)?;
                access.has_token(&token)
            }
        };
        if self
            .current_config()
            .as_ref()
            .is_none_or(|original| original.device_id != config.device_id)
            || !current
            || url::Url::parse(&config.access_url).ok().as_ref() != Some(access.base_url())
        {
            return Err(CoreError::Conflict(
                "pairing changed while checking authorization".into(),
            ));
        }
        Ok(())
    }

    #[cfg(any(unix, windows))]
    pub(super) fn try_prepare_revocation_cache(&self, directory: &std::fs::File) -> bool {
        let mut slot = match self.cache.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::WouldBlock) => return false,
            Err(std::sync::TryLockError::Poisoned(_)) => return true,
        };
        if slot.is_some() {
            return true;
        }
        let Some(config) = self.current_config() else {
            return true;
        };
        let Ok(Some(bytes)) = self
            .options
            .secrets
            .load(&keys::cache_key(&config.device_id))
        else {
            return true;
        };
        let Ok(key) = <[u8; 32]>::try_from(bytes) else {
            return true;
        };
        if let Ok(cache) = Cache::open_existing_verified(
            &self.options.data_dir.join("cache.sqlite3"),
            key,
            directory,
        ) {
            *slot = Some(Arc::new(cache));
        }
        true
    }

    #[cfg(unix)]
    fn try_cached_for_revocation(&self) -> Result<Option<Arc<Cache>>, ()> {
        match self.cache.try_lock() {
            Ok(slot) => Ok(slot.clone()),
            Err(std::sync::TryLockError::WouldBlock) => Err(()),
            Err(std::sync::TryLockError::Poisoned(_)) => Ok(None),
        }
    }

    /// An authorization check or explicit revocation awaits reconciliation.
    pub fn authorization_verification_pending(&self) -> CoreResult<bool> {
        Ok(revoked_commands::marker(&self.options.data_dir)?
            .is_some_and(|state| state.starts_with("pending:")))
    }

    /// Whether a cleanup conflict requires inspection before pairing again.
    pub fn revocation_cleanup_requires_inspection(&self) -> CoreResult<bool> {
        Ok(revoked_commands::marker(&self.options.data_dir)?
            .as_deref()
            .and_then(revoked_commands::confirmed_phase)
            == Some("conflict"))
    }

    /// Whether an interrupted or failed identity snapshot needs manual review.
    pub fn revoked_identity_retention_unverified(&self) -> CoreResult<bool> {
        #[cfg(unix)]
        let (marker, warning) =
            revoked_commands::marker_with_retention_warning(&self.options.data_dir)?;
        #[cfg(not(unix))]
        let (marker, warning) = (
            revoked_commands::marker(&self.options.data_dir)?,
            self.options
                .data_dir
                .join("revocation-retention-warning")
                .exists(),
        );
        Ok(warning
            || marker.is_some_and(|state| {
                matches!(
                    revoked_commands::confirmed_phase(&state),
                    Some("check" | "waiting" | "lost" | "conflict")
                ) || (state.starts_with("pending:") && self.current_config().is_none())
            }))
    }

    /// List opaque request identities retained after a device grant was revoked.
    pub fn unconfirmed_revoked_commands(&self) -> CoreResult<Vec<String>> {
        match crate::security::device::existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        )? {
            Some(device_id) => revoked_commands::list(&self.options.data_dir, &device_id),
            None => Ok(Vec::new()),
        }
    }

    /// Run the complete pairing flow. `decide` is called after HELLO with the
    /// Noise-derived fingerprint; rejecting or mismatching never sends msg3.
    #[cfg(test)]
    pub(crate) async fn pair<F>(&self, uri: &str, decide: F) -> CoreResult<PairingOutcome>
    where
        F: FnOnce(&PairingPrompt) -> PairingDecision,
    {
        self.connect_standalone(uri, decide).await
    }

    /// Connect from a Standalone invitation and select the activated Host.
    pub async fn connect_standalone<F>(&self, uri: &str, decide: F) -> CoreResult<PairingOutcome>
    where
        F: FnOnce(&PairingPrompt) -> PairingDecision,
    {
        self.connect_standalone_as(uri, decide, "").await
    }

    /// Pair and carry `display_name` inside the Noise HELLO. The name is a
    /// label. An empty name stays empty after sanitizing.
    pub async fn connect_standalone_as<F>(
        &self,
        uri: &str,
        decide: F,
        display_name: &str,
    ) -> CoreResult<PairingOutcome>
    where
        F: FnOnce(&PairingPrompt) -> PairingDecision,
    {
        if self
            .instance
            .as_ref()
            .is_some_and(|instance| instance.configuration.service != ClientService::Standalone)
        {
            return Err(CoreError::InvalidInput(
                "invitations require the standalone service".into(),
            ));
        }
        let parsed = parse_pairing_uri(uri).map_err(CoreError::from_invitation_parse)?;
        self.ensure_instance_state()?;
        let guard = self.identity_lock()?;
        self.refresh_regional_state()?;
        let identity = self.device_identity_locked(&guard)?;
        if self.is_paired() {
            let config = self.require_config()?;
            // A single Standalone instance binds one Access origin. Decide a
            // different server locally, before any Access call: it names the
            // bound origin (`server_mismatch`) and refuses a same-authority
            // HTTPS -> HTTP replacement (`insecure_downgrade`) instead of
            // rewriting the scheme. Only the same-origin path needs the Host
            // listing below.
            if !crate::api::config::same_access_origin(
                parsed.access_url.as_str(),
                &config.access_url,
            ) {
                let policy = self.transport_policy();
                let bound = crate::api::config::persisted_access_url_with_policy(
                    &config.access_url,
                    policy,
                )?;
                if whalerein_endpoint::downgrade_conflict(&parsed.access_url, &bound) {
                    return Err(CoreError::InsecureDowngrade);
                }
                return Err(CoreError::ServerMismatch {
                    bound_origin: whalerein_endpoint::canonical_origin(bound)
                        .as_str()
                        .to_owned(),
                });
            }
            // Refuse a plaintext `ws://` override when the bound Standalone
            // origin uses HTTPS/WSS.
            if let Some(ws_raw) = parsed.ws_url.as_deref() {
                let policy = self.transport_policy();
                if let (Ok(bound), Ok(attempted_ws)) = (
                    crate::api::config::persisted_access_url_with_policy(
                        &config.access_url,
                        policy,
                    ),
                    whalerein_endpoint::parse_websocket_url_with_policy(ws_raw, policy),
                ) {
                    let bound_ws = config
                        .ws_url
                        .as_deref()
                        .and_then(|value| {
                            whalerein_endpoint::parse_websocket_url_with_policy(value, policy).ok()
                        })
                        .unwrap_or_else(|| {
                            let mut derived = bound.clone();
                            let _ = derived.set_scheme(if bound.scheme() == "https" {
                                "wss"
                            } else {
                                "ws"
                            });
                            derived
                        });
                    if whalerein_endpoint::downgrade_conflict(&attempted_ws, &bound_ws) {
                        return Err(CoreError::InsecureDowngrade);
                    }
                }
            }
            load_or_create_cache_key(&self.options.secrets, &config.device_id)?;
            match self.hosts().await {
                // A signed invitation on the same Access origin starts a
                // fresh proof. The Host decides whether its old grant is
                // active, even while Access is awaiting the revocation.
                Ok(_)
                    if crate::api::config::same_access_origin(
                        parsed.access_url.as_str(),
                        &config.access_url,
                    ) => {}
                Ok(_) => {}
                Err(CoreError::Revoked | CoreError::RevokedRetentionUnverified) => {
                    self.runtime.accept_pairing()
                }
                Err(CoreError::NotPaired) => {
                    let config = self.require_config()?;
                    if self.load_pending_pairing(&config.device_id)?.is_some() {
                        return Err(CoreError::NotPaired);
                    }
                    self.clear_local_pairing(&config.device_id)?;
                }
                Err(error) => return Err(error),
            }
        }
        let device_id = identity.device_id.clone();
        // The preview is advisory only. Read it before the prompt (including
        // the resume prompt) and fall back to empty fields on any failure so
        // unavailable, malformed or slow Access metadata never blocks pairing.
        let (_, access_http, provider_http) = self.http_clients()?;
        let access = AccessClient::with_clients(
            parsed.access_url.clone(),
            None,
            access_http,
            provider_http,
            self.diagnostics.clone(),
        )?;
        #[cfg(test)]
        let access = {
            let mut access = access;
            if let Some(timeout) = *self.directory_timeout.lock().unwrap() {
                access.set_directory_timeout(timeout);
            }
            access
        };
        let directory = access
            .host_directory(parsed.access_url.as_str(), &parsed.host_id, &parsed.token)
            .await
            .unwrap_or_else(|_| HostDirectoryPreview::default());
        if let Some(pending) = self.load_pending_pairing(&device_id)? {
            if !crate::api::config::same_access_origin(
                &pending.config.access_url,
                parsed.access_url.as_str(),
            ) || pending.config.host_id != parsed.host_id
            {
                return Err(CoreError::Conflict(
                    "a pairing is pending; resume it before pairing elsewhere".into(),
                ));
            }
            if pending.finish.token != parsed.token {
                match self.resume_pending_pairing(pending, &identity).await {
                    Err(error) if error.pairing_closed() => {}
                    Err(error) => return Err(error),
                    Ok(_) => {
                        return Err(CoreError::Conflict(
                            "previous pairing recovered; retry the new invitation".into(),
                        ));
                    }
                }
            } else {
                let fingerprint = crate::util::normalize_fingerprint(
                    pending
                        .config
                        .host_fingerprint
                        .as_deref()
                        .ok_or(CoreError::NotPaired)?,
                );
                let decision = crate::pairing::resolve_pairing_decision(
                    &parsed,
                    &PairingPrompt {
                        host_id: parsed.host_id.clone(),
                        access_url: parsed.access_url.to_string(),
                        fingerprint: fingerprint.clone(),
                        fingerprint_display: crate::util::format_fingerprint(&fingerprint),
                        display_name: directory.display_name.clone(),
                        os_family: directory.os_family.clone(),
                    },
                    decide,
                );
                if !decision.approve {
                    return Err(CoreError::PairingCancelled);
                }
                if let Some(expected) = decision.expected_fingerprint {
                    if crate::util::normalize_fingerprint(&expected) != fingerprint {
                        return Err(CoreError::FingerprintMismatch {
                            expected,
                            actual: fingerprint,
                        });
                    }
                }
                return self.resume_pending_pairing(pending, &identity).await;
            }
        }
        let pairing_guard =
            crate::security::device::ProfileLock::acquire_admission_waiting(&self.options.data_dir)
                .map_err(pairing_recovery::pairing_admission_error)?;
        let pairing_marker = revoked_commands::marker_in(pairing_guard.directory())?;
        let pairing_epoch = revoked_commands::ensure_pairing_epoch_in(pairing_guard.directory())?;
        drop(pairing_guard);
        if let Some(marker) = pairing_marker.as_deref() {
            // A service-denial observation never authorizes cleanup and does
            // not block the user's explicit new pairing. It is cleared only
            // after the new profile commits; an explicit revoke intent or a
            // confirmed cleanup still requires its own reconciliation.
            let service_denial = marker.starts_with("pending:observe:");
            if !service_denial
                && (!matches!(
                    revoked_commands::confirmed_phase(marker),
                    Some("saved" | "lost")
                ) || self.config_store().load()?.is_some())
            {
                return Err(CoreError::Revoked);
            }
        }
        let (mut session, hello) = PairingInitiator::start_named(
            &parsed,
            &device_id,
            &identity.key,
            default_capabilities(),
            display_name,
        )?;

        let hello_response = access.pair_claim(&hello).await.map_err(|error| {
            CoreError::invitation_claim_classification(&error)
                .unwrap_or_else(|| CoreError::from_pairing_hello_access(error))
        })?;
        let confirmation = session.accept_hello(&hello_response)?;
        if let Some(current) = self.current_config() {
            let existing = if current.host_id == confirmation.host_id {
                current.host_fingerprint.as_ref()
            } else {
                current.host_fingerprints.get(&confirmation.host_id)
            };
            if let Some(existing) = existing {
                if !crate::pairing::fingerprints_match(existing, &confirmation.fingerprint) {
                    session.cancel();
                    return Err(CoreError::Security("Host fingerprint changed".into()));
                }
            }
        }
        let prompt = PairingPrompt {
            host_id: confirmation.host_id.clone(),
            access_url: confirmation.access_url.clone(),
            fingerprint: confirmation.fingerprint.clone(),
            fingerprint_display: confirmation.fingerprint_display.clone(),
            display_name: directory.display_name,
            os_family: directory.os_family,
        };
        let decision = crate::pairing::resolve_pairing_decision(&parsed, &prompt, decide);
        if !decision.approve {
            session.cancel();
            return Err(CoreError::PairingCancelled);
        }
        if let Some(expected) = &decision.expected_fingerprint {
            let normalized = crate::util::normalize_fingerprint(expected);
            if normalized != confirmation.fingerprint {
                session.cancel();
                return Err(CoreError::FingerprintMismatch {
                    expected: normalized,
                    actual: confirmation.fingerprint,
                });
            }
        }
        session.confirm(&decision)?;
        let finish = session.write_finish()?;
        let mut persisted = PersistedConfig::new(
            parsed.access_url.to_string(),
            self.ws_override().or(parsed.ws_url.clone()),
            parsed.host_id.clone(),
            device_id.clone(),
        );
        persisted.host_fingerprint = Some(confirmation.fingerprint.clone());
        let pending = pairing_recovery::PendingPairing {
            config: persisted.clone(),
            finish: finish.clone(),
            device_public_key: identity.key.public_key().to_vec(),
            admission_marker: pairing_marker.clone(),
            admission_epoch: pairing_epoch.clone(),
        };
        self.save_pending_pairing(&pending, pairing_marker.as_deref())?;
        let finish_response = match self.await_standalone_approval(&access, &pending).await {
            Ok(reply) => reply,
            Err(error) => {
                self.settle_pairing_terminal(&pending, &error)?;
                return Err(error);
            }
        };
        if !crate::pairing::matches_device_key(&finish_response, &pending.device_public_key)
            || finish_response.grant_id.is_empty()
        {
            return Err(CoreError::Security(
                "pairing activation response mismatch".into(),
            ));
        }
        let completion = session.complete(&finish_response)?;
        #[cfg(feature = "protocol-testing")]
        if let Some(path) = std::env::var_os("WHALEREIN_TEST_PAIR_BEFORE_CONFIG_BARRIER") {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"paused")
                .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        // Commit the Host-owned grant identity with the profile it belongs to.
        // The value is opaque and copied from the authenticated FINISH reply.
        persisted.set_host_grant_id(&parsed.host_id, &completion.grant_id);
        let host_grant_id = persisted
            .host_grant_id_for(&parsed.host_id)
            .map(str::to_owned);
        self.finish_pairing_config(
            persisted,
            &completion.device_token,
            pairing_marker.as_deref(),
            pairing_epoch.as_deref(),
        )?;
        let outcome = PairingOutcome {
            operation_id: Some(finish.claim_id),
            host_id: parsed.host_id,
            device_id,
            fingerprint: completion.host_fingerprint,
            access_url: parsed.access_url.to_string(),
            host_grant_id,
        };
        self.complete_standalone_pairing(&outcome)?;
        Ok(outcome)
    }

    // -----------------------------------------------------------------
    // Snapshot API
    // -----------------------------------------------------------------

    /// Remove exactly one Standalone Host from this device.
    ///
    /// The target Host's pin, grant, pending FINISH journal and Host-scoped
    /// local cache (sessions, drafts, catalogs, conversation views, history
    /// receipts, commands) are cleared and its live connection is dropped. A
    /// remaining pinned Host is promoted into the primary slot; when the target
    /// was the last Host the pairing profile is deleted so the instance becomes
    /// unpaired but is kept (manifest, materialized TOML, CA and device identity
    /// all survive). The operation is idempotent for an already-removed Host
    /// only in the sense that it reports `not_found`; callers reload the shell.
    pub async fn remove_standalone_host(&self, host_id: &str) -> CoreResult<()> {
        if whalerein_proto::validate_id(whalerein_proto::IdKind::Host, host_id).is_err() {
            return Err(CoreError::InvalidInput("invalid Host identity".into()));
        }
        if self
            .instance
            .as_ref()
            .is_some_and(|instance| instance.configuration.service != ClientService::Standalone)
        {
            return Err(CoreError::InvalidInput(
                "host removal requires the standalone service".into(),
            ));
        }
        let _guard = self.identity_lock()?;
        self.refresh_regional_state()?;
        let mut config = self.require_config()?;
        let is_primary = config.host_id == host_id;
        let pinned = config.host_fingerprints.contains_key(host_id);
        let granted = config.host_grant_ids.contains_key(host_id);
        if !is_primary && !pinned && !granted {
            return Err(CoreError::NotFound("standalone Host".into()));
        }
        // Drop the live connection/observation before its row disappears.
        self.disconnect_host(host_id);
        // Clear the Host-scoped cache. A profile that never created a cache
        // must not create one here.
        if self.options.data_dir.join("cache.sqlite3").is_file() {
            self.cache()?.delete_host(host_id)?;
        }
        // Remove a pending pairing FINISH that belongs to the removed Host, so a
        // later recovery cannot resurrect it.
        if let Some(pending) = self.load_pending_pairing(&config.device_id)? {
            if pending.config.host_id == host_id {
                let _ = self
                    .options
                    .secrets
                    .delete(&keys::pending_pairing(&config.device_id));
            }
        }
        // Cold-launch routing must not point at a Host this device no longer has.
        // Both the last-session pointer and the persisted default-Host pointer
        // name a target for the next launch / unqualified operation, so both are
        // retired here. The Cloud removal path already clears the default Host.
        if self.default_host()?.as_deref() == Some(host_id) {
            self.clear_default_host()?;
        }
        if self
            .last_session()?
            .is_some_and(|session| session.host_id == host_id)
        {
            self.clear_last_session()?;
        }
        config.host_fingerprints.remove(host_id);
        config.host_grant_ids.remove(host_id);
        if !is_primary {
            self.config_store().save(&config)?;
            *self.config.write().expect("config lock") = Some(config);
            return Ok(());
        }
        // The primary Host is going away. Promote a remaining pinned Host, or
        // clear the profile entirely when this was the last one.
        let promoted = config
            .host_fingerprints
            .iter()
            .next()
            .map(|(id, pin)| (id.clone(), pin.clone()));
        match promoted {
            Some((promoted_id, pin)) => {
                config.host_fingerprints.remove(&promoted_id);
                let grant = config.host_grant_ids.remove(&promoted_id);
                config.host_id = promoted_id;
                config.host_fingerprint = Some(pin);
                config.host_grant_id = grant;
                self.config_store().save(&config)?;
                *self.config.write().expect("config lock") = Some(config);
            }
            None => {
                // Last Host: unpaired but kept. The device identity, cache key
                // and instance files stay so a later pairing reuses them.
                let _ = self
                    .options
                    .secrets
                    .delete(&keys::device_token(&config.device_id));
                self.config_store().delete()?;
                *self.config.write().expect("config lock") = None;
            }
        }
        Ok(())
    }

    /// One regional Host-directory read plus its authorization settlement.
    ///
    /// This is the network half of [`Core::hosts`]: it refuses a partial
    /// listing, settles a service-admission denial against the retained Cloud
    /// session, and clears a `pending:observe:` revocation marker exactly once
    /// after the same successful read that used to own it. It performs **no**
    /// cache write, so a caller that already holds a probed directory (see
    /// [`Core::status_report`]) can persist it through [`Core::persist_hosts`]
    /// instead of reading Access a second time.
    pub(crate) async fn probe_hosts_once(&self) -> CoreResult<Vec<HostInfo>> {
        let access = self.access_client().await?;
        let prior = revoked_commands::marker(&self.options.data_dir)?;
        let listed = access.list_hosts().await.map_err(CoreError::from);
        if listed.is_ok()
            && prior
                .as_ref()
                .is_some_and(|v| v.starts_with("pending:observe:"))
        {
            let _admission = crate::security::device::ProfileLock::acquire_admission_async(
                &self.options.data_dir,
                std::time::Instant::now() + Duration::from_secs(30),
            )
            .await
            .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
            self.verify_access_generation(&access)?;
            if let Some(id) = prior.as_deref() {
                revoked_commands::clear_owned_pending_in(_admission.directory(), id)?;
            }
        }
        Ok(self
            .settle(listed)
            .await?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// Persist one authoritative Host directory through the single cache writer.
    ///
    /// This is the local half of [`Core::hosts`]: the profile admission lock is
    /// re-checked under the same lock the cache opens with, so a directory read
    /// that raced a revocation cannot be cached afterwards. `sync.store_hosts`
    /// remains the only Host-directory write.
    pub(crate) async fn persist_hosts(&self, hosts: Vec<HostInfo>) -> CoreResult<()> {
        let sync = self.sync_service();
        #[cfg(all(unix, feature = "protocol-testing"))]
        if let Some(path) = std::env::var_os("WHALEREIN_TEST_HOST_SYNC_BARRIER") {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"paused")
                .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
            while path.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        #[cfg(unix)]
        let _admission = {
            let guard = crate::security::device::ProfileLock::acquire_admission_shared_waiting(
                &self.options.data_dir,
            )
            .map_err(|_| CoreError::Unavailable("profile admission lock unavailable".into()))?;
            if let Some(error) = Self::admission_revocation_error(
                revoked_commands::marker_in(guard.directory())?.as_deref(),
                revoked_commands::retention_warning_in(guard.directory()),
            ) {
                return Err(error);
            }
            guard
        };
        match sync {
            Ok(sync) => sync.store_hosts(&hosts)?,
            Err(error @ (CoreError::Revoked | CoreError::RevokedRetentionUnverified)) => {
                return Err(error);
            }
            Err(_) => {}
        }
        Ok(())
    }

    pub async fn hosts(&self) -> CoreResult<Vec<HostInfo>> {
        let hosts = self.probe_hosts_once().await?;
        self.persist_hosts(hosts.clone()).await?;
        Ok(hosts)
    }

    /// The locally cached Host directory, read without any network call.
    ///
    /// This is the `sync.load_hosts` read that `regional_hosts(degrade)`
    /// already uses as its offline fallback. It never contacts Access, so a
    /// cache-first shell load can render the last directory while the
    /// authoritative probe is still in flight.
    pub async fn cached_hosts(&self) -> CoreResult<Vec<HostInfo>> {
        Ok(self.hydrate_cached_hosts(self.sync_service()?.load_hosts()?))
    }

    /// Persist Cloud directory display names onto cached Host rows (best-effort).
    pub(crate) fn cache_host_display_names(&self, names: &[(String, String)]) {
        if names.is_empty() {
            return;
        }
        if let Ok(sync) = self.sync_service() {
            let _ = sync.update_host_display_names(names);
        }
    }

    /// Alias kept for the architecture's `listHosts()` shape.
    #[cfg(test)]
    pub async fn list_hosts(&self) -> CoreResult<Vec<HostInfo>> {
        self.hosts().await
    }

    #[cfg(test)]
    pub async fn get_host(&self, host_id: &str) -> CoreResult<HostInfo> {
        let cache = self.cache()?;
        if let Some(host) = cache
            .load_hosts()?
            .into_iter()
            .find(|host| host.host_id == host_id)
        {
            return Ok(host);
        }
        self.hosts()
            .await?
            .into_iter()
            .find(|host| host.host_id == host_id)
            .ok_or_else(|| CoreError::NotFound("host not found".into()))
    }

    /// The authoritative device connection for one Host, if it was opened.
    ///
    /// A Host that was never connected has no snapshot; callers must not read
    /// "absent" as offline.
    pub fn connection_snapshot(&self, host_id: &str) -> Option<ConnectionSnapshot> {
        self.connections.snapshot(host_id)
    }

    /// Open (or reuse) the Host connection and wait for its first usable state.
    ///
    /// This is the app-level probe: it performs a real WebSocket handshake and
    /// subscription, so a success means the Host is reachable now, not that it
    /// was reachable when the app started.
    pub async fn connect_host(&self, host_id: &str) -> CoreResult<ConnectionSnapshot> {
        let connection = self.host_connection(host_id).await?;
        let snapshot = connection.snapshot();
        if snapshot.state == ConnectionState::Connected {
            return Ok(snapshot);
        }
        // Bounded so a caller that probes (the CLI, an app launch) reports what
        // is true now instead of blocking on a retry loop. A slow or absent
        // Host simply keeps its current state; the connection keeps trying.
        match tokio::time::timeout(
            Duration::from_secs(5),
            self.wait_host_transport(host_id, &connection, &Cancellation::new()),
        )
        .await
        {
            Ok(Ok(())) => Ok(connection.snapshot()),
            Ok(Err(error)) => Err(error),
            Err(_) => Ok(connection.snapshot()),
        }
    }

    /// Wait for an already-paired Host to admit the Device over WebSocket and
    /// establish its authenticated Host channel. Timing out leaves the durable
    /// pairing available for another connection attempt.
    pub async fn await_paired_host_ready(
        &self,
        host_id: &str,
        timeout: Duration,
    ) -> CoreResult<()> {
        self.ensure_authorized_host(host_id)?;
        tokio::time::timeout(timeout, async {
            self.ready_host_transport(
                host_id,
                self.cloud_transport().await?,
                &Cancellation::new(),
                |_| (),
            )
            .await?;
            self.ensure_channel(host_id, false).await?;
            Ok(())
        })
        .await
        .map_err(|_| CoreError::Timeout)?
    }

    /// Refresh the authoritative connection of one Host for presentation.
    ///
    /// This is the single resolution path for `host list` and `host status`:
    /// the live probe runs first, and a failed probe yields the last-known
    /// snapshot instead of discarding a real state. The returned error code is
    /// the probe failure, if any. `(None, None)` means the Host was neither
    /// probed nor ever connected, so callers must present `unknown`; they must
    /// never substitute the Cloud directory's presence.
    pub async fn observe_host_connection(
        &self,
        host_id: &str,
    ) -> (Option<ConnectionSnapshot>, Option<&'static str>) {
        match self.connect_host(host_id).await {
            Ok(snapshot) => (Some(snapshot), None),
            Err(error) => (self.connection_snapshot(host_id), Some(error.code())),
        }
    }

    /// Open the connection without waiting for it, for a background monitor.
    /// Test-only: exercise the production WebSocket query lane.
    #[cfg(test)]
    pub(crate) fn use_ws_queries(&self) {
        self.legacy_http_queries
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) async fn host_connection(
        &self,
        host_id: &str,
    ) -> CoreResult<Arc<crate::connection::HostConnection>> {
        if self.connections.running(host_id).is_none()
            && self.instance.as_ref().is_some_and(|i| i.cloud.is_some())
        {
            // The data plane never waits for the control plane. A persisted
            // profile with a dialable route connects immediately and lets the
            // background directory reconciliation (`reconcile_directory_routes`)
            // correct it; only a profile with no route at all needs a
            // synchronous Central lookup before its first dial.
            if !self.has_cached_access_route() {
                let _ = self.refresh_cloud_host_route(host_id).await;
            }
            let core = self.clone();
            tokio::spawn(async move {
                let _ = core.probe_and_report_node_quality(false).await;
            });
        }
        let regional = self.cloud_transport().await?;
        self.host_connection_with(host_id, regional).await
    }

    /// Whether the persisted profile can dial Access without a Central lookup.
    ///
    /// An explicit WebSocket endpoint or any persisted Access origin is a route
    /// to dial. Only a fresh Cloud profile that has not learned its Access
    /// origin yet must ask the directory synchronously before connecting.
    fn has_cached_access_route(&self) -> bool {
        let Some(config) = self.current_config() else {
            return false;
        };
        self.ws_override().is_some() || config.ws_url.is_some() || !config.access_url.is_empty()
    }

    /// Open the connection with the already-resolved regional authority.
    ///
    /// The observation path resolves the region itself (it also watches it for
    /// changes), so it must not resolve it twice.
    pub(crate) async fn host_connection_with(
        &self,
        host_id: &str,
        regional: Option<crate::account::native::RegionalSession>,
    ) -> CoreResult<Arc<crate::connection::HostConnection>> {
        if let Some(existing) = self.connections.running(host_id) {
            return Ok(existing);
        }
        let input = self.connection_input(host_id, regional)?;
        Ok(self.connections.connect(input))
    }

    /// Everything a connection needs, gathered from the current authority.
    pub(super) fn connection_input(
        &self,
        host_id: &str,
        regional: Option<crate::account::native::RegionalSession>,
    ) -> CoreResult<crate::connection::ConnectionInput> {
        let config = self.require_config()?;
        let token = match &regional {
            Some(session) => session
                .permit()
                .ok_or(CoreError::AuthenticationRequired)?
                .to_owned(),
            None => load_device_token(&self.options.secrets, &config.device_id)?
                .ok_or(CoreError::NotPaired)?,
        };
        // A managed connection renews its short-lived permit asynchronously
        // while the socket stays up. `cloud_transport` awaits an in-flight
        // renewal and re-reads the stored session; the connection invokes this
        // callback from a background task, never from its read loop.
        let permit_expires_at = regional
            .as_ref()
            .and_then(|session| session.permission())
            .map(|permit| permit.expires_at);
        let permit_refresh = regional.is_some().then(|| {
            let core = self.clone();
            Arc::new(move || {
                let core = core.clone();
                Box::pin(async move {
                    match core.cloud_transport().await {
                        Ok(Some(session)) => match session.permission() {
                            Some(permit) if !permit.permit.is_empty() => {
                                crate::access::ws::PermitRefresh::Fresh {
                                    token: permit.permit.clone(),
                                    expires_at: permit.expires_at,
                                }
                            }
                            _ => crate::access::ws::PermitRefresh::Pending,
                        },
                        Ok(None) => crate::access::ws::PermitRefresh::Pending,
                        Err(
                            CoreError::AuthenticationRequired
                            | CoreError::Unauthorized
                            | CoreError::Revoked,
                        ) => crate::access::ws::PermitRefresh::Rejected,
                        Err(_) => crate::access::ws::PermitRefresh::Pending,
                    }
                }) as crate::access::ws::PermitRefreshFuture
            }) as crate::access::ws::PermitRefreshFn
        });
        let route_refresh = regional.is_some().then(|| {
            let core = self.clone();
            let host = host_id.to_owned();
            Arc::new(move || {
                let core = core.clone();
                let host = host.clone();
                Box::pin(async move {
                    // The migration helper owns stop + replacement scheduling
                    // so every caller (disconnect refresh, directory pass and
                    // pairing) redials a running Host exactly once.
                    core.refresh_cloud_host_route(&host).await.unwrap_or(false)
                })
                    as std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
            })
                as Arc<
                    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
                        + Send
                        + Sync,
                >
        });
        let hub_lost = {
            let core = self.clone();
            let host = host_id.to_owned();
            Some(Arc::new(move || core.clear_authority_for_host(&host))
                as Arc<dyn Fn() + Send + Sync>)
        };
        Ok(crate::connection::ConnectionInput {
            host_id: host_id.to_owned(),
            device_id: config.device_id.clone(),
            settings: self.ws_settings(&config)?,
            token,
            permit_refresh,
            permit_expires_at,
            route_refresh,
            hub_lost,
            cloud_session: regional.map(|mut session| std::mem::take(&mut session.id)),
            runtime: self.runtime.clone(),
            diagnostics: self.diagnostics.clone(),
            queue_bytes: self.transport_budget().reserved_bytes as usize,
        })
    }

    /// Close the Host connection. Sessions attached to it are interrupted.
    pub fn disconnect_host(&self, host_id: &str) {
        self.connections.disconnect(host_id);
    }

    /// The live connection handle for one Host. Test-only: production consumers
    /// observe snapshots, not the owner.
    #[cfg(test)]
    pub(crate) fn running_connection_for_test(
        &self,
        host_id: &str,
    ) -> Option<Arc<crate::connection::HostConnection>> {
        self.connections.running(host_id)
    }

    /// App-wide stream of connection transitions, independent of any session.
    pub fn subscribe_connections(&self) -> tokio::sync::broadcast::Receiver<ConnectionSnapshot> {
        self.connections.subscribe()
    }

    /// Clear one Host's reconnect backoff counter.
    ///
    /// Reserved for proven liveness or an explicit "the network path came
    /// back" signal: a single failed attempt, or a connectivity wake, must
    /// keep the exponential delay so a flapping Host cannot reconnect in a
    /// tight loop.
    pub(crate) fn reset_reconnect(&self, host_id: &str) {
        self.runtime.reset_reconnect(host_id);
        self.diagnostics.begin_resume_trace();
        // A foreground resume or a restored network path invalidates every
        // idle HTTP socket iOS may have frozen half-open. The shared TLS
        // session cache is deliberately preserved.
        self.invalidate_http_pool();
    }

    /// App-wide stream of Host-authored catalog invalidation hints `(host_id, version)`.
    pub fn subscribe_catalog_changes(&self) -> tokio::sync::broadcast::Receiver<(String, u64)> {
        self.connections.subscribe_catalog_changes()
    }

    /// Confirm that this profile currently authorizes one Host identity.
    ///
    /// Discovery must never imply that an unknown or unpinned Host can be used:
    /// an unqualified Host argument is a lookup, not a reason to re-pair.
    pub(super) fn ensure_authorized_host(&self, host_id: &str) -> CoreResult<()> {
        let config = self.require_config()?;
        if host_id == config.host_id || config.host_fingerprints.contains_key(host_id) {
            Ok(())
        } else {
            Err(CoreError::NotFound("Host is not authorized".into()))
        }
    }

    /// Revoke grants and stop reconnects while preserving the profile identity.
    /// Clears the token, cache key and pairing configuration. Call
    /// `revoked_identity_retention_unverified` after success to surface a
    /// possibly incomplete unconfirmed-command snapshot.
    ///
    /// This is an explicit user action, so it completes the local cleanup even
    /// when Access already rejects the stored device token; that rejection
    /// only confirms the remote grant is gone. Ordinary device-token calls
    /// never clean up on the same rejection. A service-denial observation left
    /// by an earlier call is superseded by this explicit intent.
    pub async fn revoke(&self) -> CoreResult<RevocationOutcome> {
        let config = self.require_config()?;
        let device_id = config.device_id.clone();
        let access = self.access_client().await?;
        let revocation_intent = {
            let _admission = crate::security::device::ProfileLock::acquire_admission_async(
                &self.options.data_dir,
                std::time::Instant::now() + Duration::from_secs(30),
            )
            .await
            .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
            self.verify_access_generation(&access)?;
            #[cfg(any(unix, windows))]
            {
                let deadline = tokio::time::Instant::now()
                    + Duration::from_millis(crate::commands::REQUEST_TTL_MS as u64);
                while !self.try_prepare_revocation_cache(_admission.directory()) {
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            match revoked_commands::marker_in(_admission.directory())? {
                Some(id) if id.starts_with("pending:revoke:") => id,
                Some(id) if id.starts_with("pending:observe:") => {
                    // A denied service check is an observation, not a
                    // revocation. The explicit revoke supersedes it and the
                    // new intent fences the stale observation.
                    let id = format!("pending:revoke:{}", crate::util::random_id(16));
                    revoked_commands::write_marker_in(_admission.directory(), &id)?;
                    id
                }
                _ => {
                    let id = format!("pending:revoke:{}", crate::util::random_id(16));
                    revoked_commands::write_marker_in(_admission.directory(), &id)?;
                    id
                }
            }
        };
        #[cfg(feature = "protocol-testing")]
        if let Some(path) = std::env::var_os("WHALEREIN_TEST_BEFORE_DELETE_BARRIER") {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"paused")
                .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        match access.delete_device(&device_id).await {
            Ok(()) => {
                #[cfg(feature = "protocol-testing")]
                if let Some(path) = std::env::var_os("WHALEREIN_TEST_DELETE_CONFIRMED_BARRIER") {
                    let path = std::path::PathBuf::from(path);
                    std::fs::write(&path, b"paused")
                        .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
                    while path.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
                self.runtime.revoke();
                // The server grant is already gone and the local credentials
                // were cleared before the cache loop. A concurrent watch may
                // still hold a SQLite read transaction, so a busy/missing
                // cache must downgrade retention to "unverified" instead of
                // failing the whole revocation (which would leave the CLI
                // believing it is still paired).
                if let Err(error) = self
                    .clear_local_pairing_async(&device_id, &revocation_intent)
                    .await
                {
                    if !Self::revocation_cleanup_only(&error) {
                        return Err(error);
                    }
                }
                Ok(RevocationOutcome {
                    device_id,
                    retention: if self.revoked_identity_retention_unverified()? {
                        RevocationRetention::Unverified
                    } else {
                        RevocationRetention::Recorded
                    },
                })
            }
            Err(error) => {
                let error = CoreError::from(error);
                if self.cloud_session_id()?.is_some() {
                    // A managed credential rejection does not establish Device
                    // removal or authorize local cleanup.
                    let rejected: CoreResult<()> = self.settle(Err(error)).await;
                    rejected?;
                    return Ok(RevocationOutcome {
                        device_id,
                        retention: if self.revoked_identity_retention_unverified()? {
                            RevocationRetention::Unverified
                        } else {
                            RevocationRetention::Recorded
                        },
                    });
                }
                if !error.device_authorization_lost() {
                    return Err(error);
                }
                // Explicit revoke: Access rejecting the stored token confirms
                // that the remote grant is already gone. Finish the same local
                // cleanup as a confirmed delete. This is the only rejection
                // path allowed to clean up, because the user asked for it.
                self.runtime.revoke();
                if let Err(cleanup) = self
                    .clear_local_pairing_async(&device_id, &revocation_intent)
                    .await
                {
                    if !Self::revocation_cleanup_only(&cleanup) {
                        return Err(cleanup);
                    }
                }
                Err(if self.revoked_identity_retention_unverified()? {
                    CoreError::RevokedRetentionUnverified
                } else {
                    CoreError::Revoked
                })
            }
        }
    }

    /// Errors that mean sensitive credentials were cleared but the pending
    /// identity snapshot or cache release must be retried.
    fn revocation_cleanup_only(error: &CoreError) -> bool {
        matches!(
            error,
            CoreError::Cache(_) | CoreError::Unavailable(_) | CoreError::RevokedRetentionUnverified
        ) || (cfg!(windows)
            && matches!(
                error,
                CoreError::Internal(message)
                    if message == "pairing cleanup incomplete"
                        || message.starts_with("sensitive credentials were cleared")
            ))
    }

    /// One exit for Access calls made with the stored device token.
    ///
    /// Host result codes can describe a lost channel rather than a lost grant.
    /// Access rejecting the stored token on its host-list endpoint is service
    /// admission loss, not a Host-confirmed revocation. It retains the pinned
    /// Hosts, device identity, cache keys and rows, drafts, pending command
    /// identities and configuration, and records only the durable observation
    /// marker that `status` reports as `revocation_pending`. Automatic cleanup
    /// remains forbidden; only an explicit local revoke/forget or a future
    /// Host-authenticated confirmation for this exact enrollment may retire
    /// the local grant. An unavailable check also preserves identity.
    pub(super) async fn settle<T>(&self, result: CoreResult<T>) -> CoreResult<T> {
        let Err(error) = result else {
            return result;
        };
        if !error.device_authorization_lost() {
            return Err(error);
        }
        if self.cloud_session_id()?.is_some() {
            // A managed credential rejection does not establish Device removal.
            let session = tokio::time::timeout(Duration::from_secs(3), async {
                self.account_client(false).await?.status().await
            })
            .await;
            if matches!(session, Ok(Err(CoreError::AuthenticationRequired))) {
                return Err(CoreError::AuthenticationRequired);
            }
            return Err(CoreError::Unavailable(
                "Host access could not be confirmed for the current Cloud session".into(),
            ));
        }
        let access = self.access_client().await?;
        let (observed_marker, observed_config) = {
            let _admission = crate::security::device::ProfileLock::acquire_admission_async(
                &self.options.data_dir,
                std::time::Instant::now() + Duration::from_secs(30),
            )
            .await
            .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
            self.verify_access_generation(&access)?;
            let config = self.config_store().load()?.ok_or(CoreError::NotPaired)?;
            (revoked_commands::marker_in(_admission.directory())?, config)
        };
        self.diagnostics
            .record_stage("access", "authorization_check", "started", error.code());
        match access.list_hosts().await {
            Err(denied) if CoreError::from(denied.clone()).device_authorization_lost() => {
                if let (Some(grant_id), Some(pin), Ok(Some(identity))) = (
                    observed_config.host_grant_id_for(&observed_config.host_id),
                    observed_config.host_fingerprint.as_deref(),
                    crate::security::load_device_identity(
                        &self.options.secrets,
                        &observed_config.device_id,
                    ),
                ) {
                    if let Ok(status) = crate::runtime::channel::self_status(
                        &access,
                        &identity,
                        &observed_config.host_id,
                        &observed_config.device_id,
                        grant_id,
                        pin,
                    )
                    .await
                    {
                        self.diagnostics.record_stage(
                            "access",
                            "self_status",
                            if status.active {
                                "grant_active"
                            } else {
                                "grant_revoked"
                            },
                            "none",
                        );
                    }
                }
                self.diagnostics.record_stage(
                    "access",
                    "authorization_check",
                    "revocation_pending",
                    error.code(),
                );
                let _admission = crate::security::device::ProfileLock::acquire_admission_async(
                    &self.options.data_dir,
                    std::time::Instant::now() + Duration::from_secs(30),
                )
                .await
                .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
                // A pairing or token that replaced the one under observation
                // owns its own state; a stale denial must not mark it.
                self.verify_access_generation(&access)?;
                if self.config_store().load()? != Some(observed_config) {
                    return Err(CoreError::Conflict(
                        "pairing changed while checking authorization".into(),
                    ));
                }
                // Record the durable pending observation on the current
                // generation. An explicit revocation intent or a completed
                // cleanup marker already owns the state and is left intact.
                if revoked_commands::marker_in(_admission.directory())?.is_none() {
                    let id = format!("pending:observe:{}", crate::util::random_id(16));
                    revoked_commands::write_marker_in(_admission.directory(), &id)?;
                }
                // Release admission before any observer pause so another
                // explicit action is not blocked by a retained observation.
                drop(_admission);
                #[cfg(feature = "protocol-testing")]
                if let Some(path) = std::env::var_os("WHALEREIN_TEST_OBSERVED_REVOKED_BARRIER") {
                    let path = std::path::PathBuf::from(path);
                    std::fs::write(&path, b"paused")
                        .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
                    while path.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }
            }
            Ok(_) => {
                self.diagnostics.record_stage(
                    "access",
                    "authorization_check",
                    "pairing_preserved",
                    "none",
                );
                let _admission = crate::security::device::ProfileLock::acquire_admission_async(
                    &self.options.data_dir,
                    std::time::Instant::now() + Duration::from_secs(30),
                )
                .await
                .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
                self.verify_access_generation(&access)?;
                // A successful service check reconciles the pending
                // observation. An explicit revoke intent or a confirmed
                // cleanup marker is never cleared here.
                if let Some(marker) = observed_marker
                    .as_deref()
                    .filter(|marker| marker.starts_with("pending:observe:"))
                {
                    revoked_commands::clear_owned_pending_in(_admission.directory(), marker)?;
                }
                return Err(error);
            }
            Err(check) => {
                self.diagnostics.record_stage(
                    "access",
                    "authorization_check",
                    "pairing_preserved",
                    CoreError::from(check).code(),
                );
                return Err(error);
            }
        }
        Err(if self.revoked_identity_retention_unverified()? {
            CoreError::RevokedRetentionUnverified
        } else {
            CoreError::Revoked
        })
    }

    pub(super) fn clear_local_pairing(&self, device_id: &str) -> CoreResult<()> {
        self.clear_local_pairing_inner(device_id, false, None)
    }

    #[cfg(unix)]
    async fn clear_local_pairing_async(
        &self,
        device_id: &str,
        expected_marker: &str,
    ) -> CoreResult<()> {
        self.clear_local_pairing_async_with_timeout(
            device_id,
            expected_marker,
            Duration::from_millis(crate::commands::REQUEST_TTL_MS as u64),
        )
        .await
    }

    #[cfg(unix)]
    pub(super) async fn clear_local_pairing_async_with_timeout(
        &self,
        device_id: &str,
        expected_marker: &str,
        timeout: Duration,
    ) -> CoreResult<()> {
        let _ = self.device_identity();
        let deadline = std::time::Instant::now() + timeout;
        let guard = crate::security::device::ProfileLock::acquire_admission_async(
            &self.options.data_dir,
            deadline,
        )
        .await
        .map_err(|_| CoreError::Unavailable("profile admission lock unavailable".into()))?;
        if revoked_commands::marker_in(guard.directory())?.as_deref() != Some(expected_marker) {
            return Err(CoreError::Conflict(
                "pairing changed while clearing authorization".into(),
            ));
        }
        match crate::security::device::existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        )? {
            Some(id) if id == device_id => {}
            _ => {
                return Err(CoreError::Conflict(
                    "profile identity changed during cleanup".into(),
                ));
            }
        }
        #[cfg(test)]
        let confirmed = if self.fail_waiting_marker.swap(false, Ordering::SeqCst) {
            Err(CoreError::Internal("synthetic marker write failure".into()))
        } else {
            revoked_commands::write_marker_in(guard.directory(), "confirmed-waiting")
        };
        #[cfg(not(test))]
        let confirmed = revoked_commands::write_marker_in(guard.directory(), "confirmed-waiting");
        if self
            .redact_pending_pairing_after_revocation(device_id, guard.directory())
            .is_err()
        {
            let _ = revoked_commands::write_marker_in(guard.directory(), "confirmed-lost");
        }
        let _ = self.clear_local_pairing_secrets(device_id);
        if confirmed.is_err() {
            // Without a durable confirmed marker, do not wait in a state that
            // cannot be recovered after cancellation or process death.
            let cached = self.try_cached_for_revocation().ok().flatten();
            let snapshot = cached
                .as_deref()
                .ok_or(crate::cache::CacheError::Missing)
                .and_then(|cache| {
                    cache.pending_commands_from_existing(guard.directory(), &self.options.data_dir)
                });
            let cleanup = self.clear_local_pairing_prepared(
                device_id,
                false,
                None,
                Some(guard),
                Some(snapshot),
                true,
            );
            cleanup?;
            return confirmed;
        }
        let cached = loop {
            match self.try_cached_for_revocation() {
                Ok(cached) => break cached,
                Err(()) if std::time::Instant::now() >= deadline => break None,
                Err(()) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        };
        let deadline = tokio::time::Instant::from_std(deadline);
        let mut guard = Some(guard);
        loop {
            let ready = {
                let directory = guard.as_ref().expect("guard").directory();
                match cached
                    .as_deref()
                    .ok_or(crate::cache::CacheError::Missing)
                    .and_then(|cache| {
                        cache.pending_commands_from_existing(directory, &self.options.data_dir)
                    }) {
                    Err(crate::cache::CacheError::Busy) => None,
                    snapshot => Some(self.clear_local_pairing_prepared(
                        device_id,
                        false,
                        None,
                        guard.take(),
                        Some(snapshot),
                        true,
                    )),
                }
            };
            if let Some(result) = ready {
                return result;
            }
            if tokio::time::Instant::now() >= deadline {
                return self.clear_local_pairing_prepared(
                    device_id,
                    false,
                    None,
                    guard.take(),
                    Some(Err(crate::cache::CacheError::Busy)),
                    true,
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(not(unix))]
    async fn clear_local_pairing_async(
        &self,
        device_id: &str,
        expected_marker: &str,
    ) -> CoreResult<()> {
        let guard = crate::security::device::ProfileLock::acquire_admission_async(
            &self.options.data_dir,
            std::time::Instant::now()
                + Duration::from_millis(crate::commands::REQUEST_TTL_MS as u64),
        )
        .await
        .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?;
        if revoked_commands::marker_in(guard.directory())?.as_deref() != Some(expected_marker) {
            return Err(CoreError::Conflict(
                "pairing changed while clearing authorization".into(),
            ));
        }
        // Match the Unix ordering: durably confirm revocation, attempt identity
        // retention, and erase the FINISH credential before final cleanup. A
        // failed retention attempt remains visible through the sticky lost phase.
        if crate::security::device::existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        )?
        .as_deref()
            != Some(device_id)
        {
            return Err(CoreError::Conflict(
                "profile identity changed during cleanup".into(),
            ));
        }
        let confirmed = revoked_commands::write_marker_in(guard.directory(), "confirmed-waiting");
        if self
            .redact_pending_pairing_after_revocation(device_id, guard.directory())
            .is_err()
        {
            let _ = revoked_commands::write_marker_in(guard.directory(), "confirmed-lost");
        }
        let _ = self.clear_local_pairing_secrets(device_id);
        self.clear_local_pairing_prepared(device_id, false, None, Some(guard))?;
        confirmed
    }

    pub(super) fn clear_local_pairing_inner(
        &self,
        device_id: &str,
        resume: bool,
        expected_marker: Option<&str>,
    ) -> CoreResult<()> {
        self.clear_local_pairing_prepared(
            device_id,
            resume,
            expected_marker,
            None,
            #[cfg(unix)]
            None,
            #[cfg(unix)]
            false,
        )
    }

    fn clear_local_pairing_prepared(
        &self,
        device_id: &str,
        resume: bool,
        expected_marker: Option<&str>,
        prepared: Option<crate::security::device::ProfileLock>,
        #[cfg(unix)] prepared_snapshot: Option<
            Result<crate::cache::LockedPendingSnapshot, crate::cache::CacheError>,
        >,
        #[cfg(unix)] force_busy: bool,
    ) -> CoreResult<()> {
        // An existing identity is already durable; reading its ID does not need
        // to contend with another process performing a pairing operation.
        let identity = match crate::security::device::existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        ) {
            Ok(Some(id)) if id == device_id => Ok(()),
            Ok(Some(_)) => Err(CoreError::Security("profile identity mismatch".into())),
            Ok(None) => self.device_identity().and_then(|identity| {
                if identity.device_id == device_id {
                    Ok(())
                } else {
                    Err(CoreError::Security("profile identity mismatch".into()))
                }
            }),
            Err(error) => Err(error.into()),
        };
        // Never create a new cache during revocation: a missing database cannot
        // prove that all pending identities were retained.
        #[cfg(not(unix))]
        let cache = self.cache.lock().expect("cache lock").clone();
        let _admission = match prepared {
            Some(guard) => guard,
            None => crate::security::device::ProfileLock::acquire_admission_waiting(
                &self.options.data_dir,
            )
            .map_err(|_| CoreError::Config("profile admission lock unavailable".into()))?,
        };
        // Forget and recreation hold the same admission lock. Recheck after
        // acquiring it so an old cleanup cannot act on a newer profile.
        match crate::security::device::existing_device_id(
            &self.options.secrets,
            &self.options.data_dir,
        )? {
            Some(id) if id == device_id => {}
            _ => {
                return Err(CoreError::Conflict(
                    "profile identity changed during cleanup".into(),
                ));
            }
        }
        let current_marker = revoked_commands::marker_in(_admission.directory())?;
        if resume && current_marker.is_none() {
            *self.config.write().expect("config lock") = self.config_store().load()?;
            return Ok(());
        }
        if expected_marker.is_some() && current_marker.as_deref() != expected_marker {
            return Err(CoreError::Conflict(
                "pairing changed while clearing authorization".into(),
            ));
        }
        if resume
            && current_marker
                .as_deref()
                .and_then(revoked_commands::confirmed_phase)
                == Some("check")
        {
            revoked_commands::write_marker_in(_admission.directory(), "confirmed-lost")?;
        }
        let fence = if resume
            && current_marker
                .as_deref()
                .and_then(revoked_commands::confirmed_phase)
                == Some("waiting")
        {
            Ok(())
        } else {
            revoked_commands::write_marker_in(_admission.directory(), "confirmed")
        };
        #[cfg(feature = "protocol-testing")]
        if fence.is_ok() {
            if let Some(path) = std::env::var_os("WHALEREIN_TEST_REVOCATION_BARRIER") {
                let path = std::path::PathBuf::from(path);
                std::fs::write(&path, b"paused")
                    .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
                while path.exists() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        // A missing starting marker can mean missing local credentials, not a
        // confirmed global revocation. Preserve pairing uncertainty in that case.
        let revocation_proven = current_marker.as_deref().is_some_and(|marker| {
            marker.starts_with("pending:revoke:")
                || marker.starts_with("pending:observe:")
                || revoked_commands::confirmed_phase(marker).is_some()
        });
        let pending_cleanup = if revocation_proven {
            self.redact_pending_pairing_after_revocation(device_id, _admission.directory())
        } else {
            Ok(())
        };
        if pending_cleanup.is_err() {
            let _ = revoked_commands::write_marker_in(_admission.directory(), "confirmed-lost");
        }
        // Credentials are not needed for the pinned plaintext identity snapshot.
        let _ = self.clear_local_pairing_secrets(device_id);
        #[cfg(unix)]
        let cached = if prepared_snapshot.is_none() {
            Some(
                self.cache
                    .try_lock()
                    .map_err(|_| CoreError::Unavailable("cache state is busy; retry".into()))?
                    .clone(),
            )
        } else {
            None
        };
        #[cfg(unix)]
        let locked_snapshot = match prepared_snapshot {
            Some(snapshot) => snapshot,
            None => cached
                .as_ref()
                .and_then(Option::as_deref)
                .ok_or(crate::cache::CacheError::Missing)
                .and_then(|cache| {
                    cache.pending_commands_from_existing(
                        _admission.directory(),
                        &self.options.data_dir,
                    )
                }),
        };
        #[cfg(unix)]
        if !force_busy && matches!(locked_snapshot, Err(crate::cache::CacheError::Busy)) {
            return Err(CoreError::Unavailable(
                "revocation cleanup is waiting for an active cache writer; retry".into(),
            ));
        }
        #[cfg(unix)]
        let snapshot_missing = matches!(locked_snapshot, Err(crate::cache::CacheError::Missing));
        #[cfg(unix)]
        let snapshot = match &locked_snapshot {
            Ok(locked) => revoked_commands::preserve_in(_admission.directory(), &locked.pending),
            Err(_) => Err(CoreError::Internal(
                "unconfirmed identity snapshot unavailable".into(),
            )),
        };
        #[cfg(not(unix))]
        let snapshot_missing = cache.is_none();
        #[cfg(not(unix))]
        let snapshot = cache
            .ok_or(crate::cache::CacheError::Missing)
            .map_err(CoreError::from)
            .and_then(|cache| {
                #[cfg(windows)]
                {
                    cache
                        .pending_commands_verified(_admission.directory(), &self.options.data_dir)
                        .map_err(Into::into)
                }
                #[cfg(not(windows))]
                {
                    cache.pending_commands().map_err(Into::into)
                }
            })
            .and_then(|pending| revoked_commands::preserve_in(_admission.directory(), &pending));
        let retention = if fence.is_ok() {
            revoked_commands::write_marker_in(
                _admission.directory(),
                if snapshot.is_ok() && pending_cleanup.is_ok() {
                    "confirmed-saved"
                } else {
                    "confirmed-lost"
                },
            )
        } else {
            Ok(())
        };
        #[cfg(feature = "protocol-testing")]
        if let Some(path) = std::env::var_os("WHALEREIN_TEST_SNAPSHOT_BEFORE_UNLINK") {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, b"paused")
                .map_err(|_| CoreError::Internal("test barrier failed".into()))?;
            while path.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        #[cfg(unix)]
        let cleanup = self.clear_local_pairing_credentials(
            device_id,
            _admission.directory(),
            locked_snapshot.as_ref().ok(),
        );
        #[cfg(not(unix))]
        let cleanup = self.clear_local_pairing_credentials(device_id, _admission.directory(), None);
        if cleanup.is_err() {
            let _ = revoked_commands::write_marker_in(_admission.directory(), "confirmed-conflict");
        }
        #[cfg(unix)]
        drop(locked_snapshot);
        cleanup?;
        pending_cleanup?;
        fence?;
        retention?;
        identity?;
        if snapshot_missing && !resume {
            return Ok(());
        }
        snapshot.map_err(|_| {
            CoreError::Internal(
                "sensitive credentials were cleared; unable to verify whether unconfirmed command or pairing identities were retained"
                    .into(),
            )
        })
    }

    pub(super) fn clear_local_pairing_secrets(&self, device_id: &str) -> CoreResult<()> {
        Self::clear_pairing_secrets_with(&self.options.secrets, device_id)
    }

    pub(super) fn clear_pairing_secrets_with(
        secrets: &std::sync::Arc<dyn SecretStore>,
        device_id: &str,
    ) -> CoreResult<()> {
        let mut failed = false;
        for key in [
            keys::device_token(device_id),
            keys::cache_key(device_id),
            keys::diagnostic_salt(device_id),
        ] {
            failed |= secrets.delete(&key).is_err();
        }
        if failed {
            Err(CoreError::Internal(
                "pairing secret cleanup incomplete".into(),
            ))
        } else {
            Ok(())
        }
    }

    pub(super) fn clear_local_pairing_credentials(
        &self,
        device_id: &str,
        directory: &std::fs::File,
        #[cfg(unix)] pinned: Option<&crate::cache::LockedPendingSnapshot>,
        #[cfg(not(unix))] _pinned: Option<&()>,
    ) -> CoreResult<()> {
        // Attempt every cleanup independently. The fence remains in place so
        // a new process can retry failed deletions using the profile identity.
        // Verified attachment bytes live outside the cache database and must
        // be swept as part of every confirmed revocation/forget cleanup; the
        // sweep works from the Core-owned directory even if the cache handle
        // is already unavailable or the database is unlinked below.
        let mut failed = self.clear_cached_attachments().is_err();
        failed |= self.clear_local_pairing_secrets(device_id).is_err();
        #[cfg(windows)]
        let mut database_bound = true;
        let cached = match self.cache.try_lock() {
            Ok(mut slot) => slot.take(),
            Err(_) => {
                failed = true;
                None
            }
        };
        if let Some(cache) = cached {
            // On Unix an already-open SQLite connection may have been opened
            // through a replaced profile path. Never mutate that connection;
            // remove only the entries bound to the held profile directory.
            #[cfg(unix)]
            drop(cache);
            #[cfg(windows)]
            {
                if cache.matches_profile(directory, &self.options.data_dir) {
                    // The SQLite rows are disposable; the token and cache key
                    // have already been removed. A Windows sharing violation
                    // must not turn a completed server revocation into a
                    // failed command.
                    let _ = cache.clear();
                } else {
                    database_bound = false;
                }
                // Closing the connection is what releases the Windows file
                // handle; clearing rows alone is not enough.
                let _ = cache.release_for_revocation();
                // Windows cannot delete an open SQLite file. Drop the last
                // connection before removing the profile entry; otherwise the
                // revocation reports incomplete cleanup and leaves the fence.
                drop(cache);
            }
            #[cfg(not(any(unix, windows)))]
            {
                failed |= cache.clear().is_err();
            }
        }
        #[cfg(unix)]
        {
            if let Some(pinned) = pinned {
                if !pinned.matches_name(directory) {
                    failed = true;
                } else {
                    failed |=
                        revoked_commands::remove_profile_entry(directory, "cache.sqlite3").is_err();
                    failed |= !pinned.removed_from_profile(directory);
                }
            } else {
                failed |=
                    revoked_commands::remove_profile_entry(directory, "cache.sqlite3").is_err();
            }
        }
        #[cfg(windows)]
        if database_bound {
            let _ = revoked_commands::remove_profile_entry(directory, "cache.sqlite3");
        }
        #[cfg(not(any(unix, windows)))]
        {
            failed |= revoked_commands::remove_profile_entry(directory, "cache.sqlite3").is_err();
        }
        for name in [
            "cache.sqlite3-journal",
            "cache.sqlite3-wal",
            "cache.sqlite3-shm",
        ] {
            #[cfg(windows)]
            let _ = revoked_commands::remove_profile_entry(directory, name);
            #[cfg(not(windows))]
            {
                failed |= revoked_commands::remove_profile_entry(directory, name).is_err();
            }
        }
        failed |= revoked_commands::remove_profile_entry(
            directory,
            self.config_store()
                .file_name()
                .to_str()
                .expect("ASCII state name"),
        )
        .is_err();
        *self.config.write().expect("config lock") = None;
        if failed {
            Err(CoreError::Internal("pairing cleanup incomplete".into()))
        } else {
            Ok(())
        }
    }

    // -----------------------------------------------------------------
    // Events / tail
    // -----------------------------------------------------------------
}
