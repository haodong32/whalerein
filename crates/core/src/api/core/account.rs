//! Device identity lifecycle, Cloud session and regional access.

use super::*;

/// In-flight client-key rotation persisted before the Cloud request. Replaying
/// the exact operation and key lets an idempotent Cloud rotation be recovered
/// after a lost response or a local commit failure.
#[derive(serde::Serialize, serde::Deserialize, zeroize::ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
struct PendingRotation {
    device_id: String,
    operation_id: String,
    identity_seed: [u8; 32],
}

/// Whether a rotation rejection can never converge by replaying the saved
/// operation/key. Transport/timeout and authentication failures stay
/// replayable; definitive rejections retire the pending record so a later
/// rotation starts fresh instead of looping on a dead operation.
fn rotation_rejection_is_terminal(error: &CoreError) -> bool {
    matches!(
        error,
        CoreError::Conflict(_)
            | CoreError::InvalidInput(_)
            | CoreError::NotFound(_)
            | CoreError::Revoked
            | CoreError::ProtocolIncompatible
            | CoreError::AuthorizationExpired
    )
}

impl Core {
    pub(super) fn refresh_regional_state(&self) -> CoreResult<()> {
        if self.instance.is_some() {
            let state = self.config_store().load()?;
            *self.config.write().expect("config lock") = state;
        }
        Ok(())
    }

    pub(crate) fn cloud_session_id(&self) -> CoreResult<Option<String>> {
        let Some(instance) = self
            .instance
            .as_ref()
            .filter(|instance| instance.cloud.is_some())
        else {
            return Ok(None);
        };
        crate::account::native::AccountClient::local_session_id(instance, &self.options.secrets)
            .and_then(|id| id.map(Some).ok_or(CoreError::AuthenticationRequired))
    }

    /// The locally retained Cloud app session identity for scoped UI state.
    ///
    /// Account app-session listings do not mark which row belongs to this app;
    /// the binding pairs this read-only identity with the list so Settings can
    /// label the current sign-in without a second session store.
    pub fn current_cloud_session_id(&self) -> CoreResult<Option<String>> {
        match self.cloud_session_id() {
            // A fresh Cloud profile has a manifest but no signed-in session.
            // For this read-only accessor that is absence, not authentication
            // failure; a real store failure still propagates.
            Err(CoreError::AuthenticationRequired) => Ok(None),
            other => other,
        }
    }

    pub(super) fn http_clients(
        &self,
    ) -> CoreResult<(reqwest::Client, reqwest::Client, reqwest::Client)> {
        let ca = self.ca_pem();
        let roots = self.platform_roots();
        {
            let guard = self.http_pool.lock().expect("http pool lock");
            if let Some(pool) = guard.as_ref() {
                if pool.ca_pem == ca && pool.platform_roots == roots {
                    return Ok((
                        pool.account.clone(),
                        pool.access.clone(),
                        pool.provider.clone(),
                    ));
                }
            }
        }
        let tls = self.tls_client_config(false)?;
        let provider_tls = self.tls_client_config(true)?;
        let account = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .use_preconfigured_tls((*tls).clone())
            .build()
            .map_err(|_| CoreError::Unavailable("HTTP client initialization failed".into()))?;
        let access = reqwest::Client::builder()
            .timeout(crate::access::http::DEFAULT_TIMEOUT)
            .user_agent(concat!("whalerein-core/", env!("CARGO_PKG_VERSION")))
            .pool_idle_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .use_preconfigured_tls((*tls).clone())
            .build()
            .map_err(|_| CoreError::Unavailable("HTTP client initialization failed".into()))?;
        let provider = reqwest::Client::builder()
            .timeout(crate::access::http::DEFAULT_TIMEOUT)
            .user_agent(concat!("whalerein-core/", env!("CARGO_PKG_VERSION")))
            .pool_idle_timeout(Duration::from_secs(15))
            .tcp_keepalive(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(5))
            .use_preconfigured_tls((*provider_tls).clone())
            .build()
            .map_err(|_| {
                CoreError::Unavailable("provider HTTP client initialization failed".into())
            })?;
        #[cfg(test)]
        self.http_pool_builds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let pool = HttpClientPool {
            ca_pem: ca,
            platform_roots: roots,
            account: account.clone(),
            access: access.clone(),
            provider: provider.clone(),
        };
        *self.http_pool.lock().expect("http pool lock") = Some(pool);
        Ok((account, access, provider))
    }

    /// Return the shared rustls configuration for this trust setup.
    ///
    /// The builder installs an in-memory `ClientSessionStore`, so keeping one
    /// `Arc<ClientConfig>` for the lifetime of the `Core` is what makes TLS 1.3
    /// session resumption work across WebSocket reconnects. HTTP clients reuse
    /// the very same configuration.
    pub(crate) fn tls_client_config(
        &self,
        provider: bool,
    ) -> CoreResult<Arc<rustls::ClientConfig>> {
        use super::TlsConfigKey;

        let key = TlsConfigKey {
            ca_pem: self.ca_pem(),
            platform_roots: self.platform_roots(),
            provider,
        };
        if let Some(config) = self
            .tls_configs
            .lock()
            .expect("tls configs")
            .get(&key)
            .cloned()
        {
            return Ok(config);
        }
        let config = if provider {
            crate::access::tls::provider_client_config(
                key.ca_pem.as_deref(),
                key.platform_roots.as_deref(),
            )
        } else {
            crate::access::tls::client_config(
                key.ca_pem.as_deref(),
                key.platform_roots.as_deref(),
                &[],
            )
        }
        .map_err(CoreError::from)?;
        self.tls_configs
            .lock()
            .expect("tls configs")
            .insert(key, Arc::clone(&config));
        Ok(config)
    }

    /// Drop idle HTTP sockets after a suspend/resume boundary without touching
    /// the shared TLS session cache.
    ///
    /// iOS may freeze the process with half-open TCP sockets in reqwest's pool;
    /// reusing one after wake makes the first control-plane request stall on
    /// retransmission. Replacing the pool forces a fresh dial while the
    /// `rustls::ClientConfig` (and its resumption tickets) survives.
    pub(super) fn invalidate_http_pool(&self) {
        *self.http_pool.lock().expect("http pool lock") = None;
    }

    pub(crate) async fn cloud_transport(
        &self,
    ) -> CoreResult<Option<crate::account::native::RegionalSession>> {
        let Some(instance) = self
            .instance
            .as_ref()
            .filter(|instance| instance.cloud.is_some())
        else {
            return Ok(None);
        };
        let identity = self.device_identity()?;
        let desired_origin = self
            .current_config()
            .map(|c| c.access_url)
            .filter(|url| !url.is_empty());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let local = match crate::account::native::AccountClient::local_session_and_regional(
            instance,
            &self.options.secrets,
            &identity.device_id,
        )? {
            Some(local) => local,
            None => {
                // A cached `expires` that passed is not proof that Cloud ended
                // the session: sliding renewal may have extended it through a
                // native call that does not return the new expiry. Attempt one
                // authoritative `/me` recovery before failing closed at the
                // transport boundary (ADR 0002); a 401 there discards the row.
                if crate::account::native::AccountClient::local_session_state(
                    instance,
                    &self.options.secrets,
                )?
                .is_stale()
                {
                    if let Ok(client) = self.account_client(false).await {
                        let _ = client.status().await;
                    }
                }
                match crate::account::native::AccountClient::local_session_and_regional(
                    instance,
                    &self.options.secrets,
                    &identity.device_id,
                )? {
                    Some(local) => local,
                    None => return Err(CoreError::AuthenticationRequired),
                }
            }
        };
        // Resolve the permit for the configured origin. A permit cached for a
        // different origin is not a hit: the keyed cache turns that into a
        // lookup miss instead of a comparison every caller must repeat.
        if let Some(region) = local
            .regional
            .and_then(|region| region.resolve(desired_origin.as_deref()))
        {
            if region.id == local.id {
                if let Some(permit) = region.permission() {
                    if permit.is_fresh(now, local.expires) {
                        self.runtime.bind_cloud_session(&region.id);
                        self.diagnostics
                            .record_resume_timing("permit_ready", "cached", None);
                        return Ok(Some(region));
                    }
                    if permit.is_usable(now, local.expires) {
                        self.spawn_background_regional_renewal(identity);
                        self.runtime.bind_cloud_session(&region.id);
                        self.diagnostics
                            .record_resume_timing("permit_ready", "background", None);
                        return Ok(Some(region));
                    }
                }
            }
        }
        let _renewal = self.regional_renewal_lock.lock().await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(local) = crate::account::native::AccountClient::local_session_and_regional(
            instance,
            &self.options.secrets,
            &identity.device_id,
        )? {
            if let Some(region) = local
                .regional
                .and_then(|region| region.resolve(desired_origin.as_deref()))
            {
                if region.id == local.id
                    && region
                        .permission()
                        .is_some_and(|permit| permit.is_fresh(now, local.expires))
                {
                    self.runtime.bind_cloud_session(&region.id);
                    self.diagnostics
                        .record_resume_timing("permit_ready", "cached", None);
                    return Ok(Some(region));
                }
            }
        }
        let region = self
            .account_client(false)
            .await?
            .regional_session_for_origin(&identity, desired_origin.as_deref())
            .await?;
        if self.cloud_session_id()?.as_deref() != Some(region.id.as_str()) {
            return Err(CoreError::AuthenticationRequired);
        }
        self.runtime.bind_cloud_session(&region.id);
        self.diagnostics
            .record_resume_timing("permit_ready", "renewed", None);
        Ok(Some(region))
    }

    fn spawn_background_regional_renewal(
        &self,
        identity: Arc<crate::security::device::DeviceIdentity>,
    ) {
        if self
            .regional_renewal_in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            struct Reset(Arc<AtomicBool>);
            impl Drop for Reset {
                fn drop(&mut self) {
                    self.0.store(false, std::sync::atomic::Ordering::Release);
                }
            }
            let _reset = Reset(core.regional_renewal_in_flight.clone());
            let _guard = core.regional_renewal_lock.lock().await;
            let desired_origin = core
                .current_config()
                .map(|c| c.access_url)
                .filter(|url| !url.is_empty());
            if let Ok(client) = core.account_client(false).await {
                let _ = client
                    .regional_session_for_origin(&identity, desired_origin.as_deref())
                    .await;
            }
        });
    }

    pub(super) fn regional_access(
        &self,
        base: Url,
        mut region: crate::account::native::RegionalSession,
    ) -> CoreResult<AccessClient> {
        let permit = region
            .permit()
            .ok_or(CoreError::AuthenticationRequired)?
            .to_owned();
        let (_, access_http, provider_http) = self.http_clients()?;
        Ok(AccessClient::with_clients(
            base,
            Some(permit),
            access_http,
            provider_http,
            self.diagnostics.clone(),
        )?
        .with_transport_budget(self.transport_budget())
        .with_cloud_session(std::mem::take(&mut region.id), self.options.secrets.clone()))
    }

    pub(crate) async fn check_managed_host_authority(
        &self,
        host_id: &str,
        region: crate::account::native::RegionalSession,
    ) -> CoreResult<()> {
        let origin = region
            .origin()
            .cloned()
            .ok_or(CoreError::AuthenticationRequired)?;
        self.regional_access(origin, region)?
            .host_authority(host_id)
            .await
            .map_err(CoreError::from)
    }

    pub(crate) async fn access_client(&self) -> CoreResult<AccessClient> {
        let config = self.require_config()?;
        let base = Url::parse(&config.access_url)
            .map_err(|_| CoreError::Config("invalid Access URL".into()))?;
        // A paired Device keeps its durable regional Access token. When the
        // Cloud account/transport service is temporarily unreachable, use that
        // saved authority instead of failing the local Host operation. A
        // definitive account refusal still propagates.
        let cloud = match self.cloud_transport().await {
            Ok(region) => region,
            Err(CoreError::Unavailable(_)) | Err(CoreError::Timeout) => None,
            Err(error @ CoreError::Api { .. }) if error.is_retryable_transport() => None,
            Err(error) => return Err(error),
        };
        if let Some(region) = cloud {
            let origin = region
                .origin()
                .cloned()
                .ok_or(CoreError::AuthenticationRequired)?;
            let access = self.regional_access(origin.clone(), region)?;
            if origin != base {
                self.adopt_cloud_route(&access, &config, None).await?;
                if let Some(id) = self.cloud_session_id()? {
                    self.runtime.bind_cloud_session(&id);
                }
            }
            return Ok(access);
        }
        let token = load_device_token(&self.options.secrets, &config.device_id)?
            .ok_or(CoreError::NotPaired)?;
        let (_, access_http, provider_http) = self.http_clients()?;
        AccessClient::with_clients(
            base,
            Some(token),
            access_http,
            provider_http,
            self.diagnostics.clone(),
        )
        .map(|access| access.with_transport_budget(self.transport_budget()))
        .map_err(Into::into)
    }

    pub(super) fn identity_lock(&self) -> CoreResult<crate::security::device::ProfileLock> {
        crate::security::device::ProfileLock::acquire_identity_waiting(&self.options.data_dir)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::WouldBlock
                    || error.raw_os_error() == Some(32)
                {
                    CoreError::Conflict("another identity operation is in progress".into())
                } else {
                    CoreError::Config("profile identity lock is unavailable".into())
                }
            })
    }

    pub(super) fn device_identity(
        &self,
    ) -> CoreResult<Arc<crate::security::device::DeviceIdentity>> {
        if let Some(identity) = self.identity.lock().expect("identity mutex").as_ref() {
            return Ok(identity.clone());
        }
        // Loading the same cached identity from concurrent Core clones is one
        // initialization, not a competing profile identity operation.
        let _init = self.identity_init.lock().expect("identity init mutex");
        if let Some(identity) = self.identity.lock().expect("identity mutex").as_ref() {
            return Ok(identity.clone());
        }
        let guard = self.identity_lock()?;
        self.device_identity_locked(&guard)
    }

    pub(super) fn device_identity_locked(
        &self,
        _guard: &crate::security::device::ProfileLock,
    ) -> CoreResult<Arc<crate::security::device::DeviceIdentity>> {
        let mut slot = self.identity.lock().expect("identity mutex");
        if let Some(identity) = slot.as_ref() {
            return Ok(identity.clone());
        }
        let config = self.current_config();
        let identity = Arc::new(crate::security::device::load_or_create(
            &self.options.secrets,
            &self.options.data_dir,
            config.as_ref().map(|config| config.device_id.as_str()),
        )?);
        *slot = Some(identity.clone());
        Ok(identity)
    }

    /// Forget the local identity only after authorization was removed explicitly.
    pub fn forget_device(&self) -> CoreResult<()> {
        self.forget_identity(false)
    }

    /// Explicit recovery when credentials/keys are lost. Remote grants remain.
    pub fn forget_local_device(&self) -> CoreResult<()> {
        self.forget_identity(true)
    }

    fn forget_identity(&self, local_only: bool) -> CoreResult<()> {
        if self.instance.is_some() && !self.options.data_dir.is_dir() {
            return Ok(());
        }
        let _guard = self.identity_lock()?;
        self.refresh_regional_state()?;
        if !local_only
            && self.is_paired()
            && !self.runtime.is_revoked()
            && !self.cloud_grants_locally_revoked()?
        {
            return Err(CoreError::Conflict(
                "revoke the active pairing before forgetting this device".into(),
            ));
        }
        let _admission =
            crate::security::device::ProfileLock::acquire_admission_waiting(&self.options.data_dir)
                .map_err(|_| CoreError::Unavailable("profile admission lock unavailable".into()))?;
        if !local_only
            && self.is_paired()
            && !self.runtime.is_revoked()
            && !self.cloud_grants_locally_revoked()?
        {
            return Err(CoreError::Conflict(
                "revoke the active pairing before forgetting this device".into(),
            ));
        }
        self.runtime.revoke();
        if let Some(config) = self.current_config() {
            self.options
                .secrets
                .delete(&keys::device_private_key(&config.device_id))?;
            self.options
                .secrets
                .delete(&keys::pending_rotation(&config.device_id))?;
            self.clear_local_pairing_credentials(&config.device_id, _guard.directory(), None)?;
        }
        crate::security::device::forget(&self.options.secrets, &self.options.data_dir)?;
        self.clear_push_state_local();
        self.clear_cloud_pairing_material()?;
        // A forgotten profile must not leave Cloud-issued permits (or the App
        // sessions that name them) resident in memory.
        self.clear_authority_state();
        // Explicit local forget retires an unconfirmed observation or
        // revocation intent: no local material remains to reconcile, and the
        // user must be able to pair again without manual cleanup. A confirmed
        // cleanup marker stays as historical evidence and is resolved by the
        // next pairing's existing generation guards.
        if let Some(marker) = revoked_commands::marker_in(_admission.directory())? {
            if marker.starts_with("pending:") {
                revoked_commands::remove_marker_in(_admission.directory())?;
            }
        }
        *self.identity.lock().expect("identity mutex") = None;
        Ok(())
    }

    /// Rotate the client installation key while preserving its client id.
    /// One atomic Cloud rotation ends every linked App session except this
    /// caller's, revokes every Host grant, replaces the key and clears the
    /// Device revocation fences; re-pair every Host afterwards.
    ///
    /// The new key and operation id are persisted before the request so a
    /// lost or timed-out response can be replayed with the same idempotent
    /// operation. Ambiguous transport/timeout and authentication failures keep
    /// that record for replay; terminal rejections (`Conflict`,
    /// `InvalidInput`, `NotFound`, `Revoked`, `ProtocolIncompatible`,
    /// `AuthorizationExpired`) or a non-active success state retire it so a
    /// later rotation starts a fresh operation/key instead of replaying one
    /// that cannot converge.
    pub async fn rotate_device(&self) -> CoreResult<()> {
        if self.instance.is_some() && !self.options.data_dir.is_dir() {
            return Ok(());
        }
        let _guard = self.identity_lock()?;
        self.refresh_regional_state()?;
        let identity = self.device_identity_locked(&_guard)?;
        let account = self.account_client(false).await?;
        let pending_key = keys::pending_rotation(&identity.device_id);
        let (key, rotate_id) = match self.load_pending_rotation(&identity.device_id)? {
            Some((operation_id, key)) => (key, operation_id),
            None => {
                let key = crate::security::identity::StaticIdentity::generate();
                let rotate_id = crate::util::random_id(16);
                let pending = PendingRotation {
                    device_id: identity.device_id.clone(),
                    operation_id: rotate_id.clone(),
                    identity_seed: *key.private_key(),
                };
                let bytes = serde_json::to_vec(&pending).map_err(|_| {
                    CoreError::Internal("pending rotation state could not be encoded".into())
                })?;
                self.options
                    .secrets
                    .save(&pending_key, &zeroize::Zeroizing::new(bytes))?;
                (key, rotate_id)
            }
        };
        let state = match account
            .rotate_client_installation(&identity.device_id, &rotate_id, key.public_key())
            .await
        {
            Ok(state) => state,
            Err(error) => {
                if rotation_rejection_is_terminal(&error) {
                    // A definitive rejection cannot be repaired by replaying
                    // the same operation; a later attempt starts fresh.
                    let _ = self.options.secrets.delete(&pending_key);
                }
                return Err(error);
            }
        };
        if state != "active" {
            // A 2xx answer with an unknown/terminal state cannot converge by
            // replaying the same operation/key; the next attempt starts fresh.
            let _ = self.options.secrets.delete(&pending_key);
            return Err(CoreError::ProtocolIncompatible);
        }
        crate::security::device::replace_key(&self.options.secrets, &self.options.data_dir, &key)?;
        self.runtime.revoke();
        self.clear_local_pairing_secrets(&identity.device_id)?;
        self.clear_cloud_pairing_material()?;
        // The rotation ends every linked App session, so cached authorities and
        // in-flight renewal markers for the old key must not survive.
        self.clear_authority_state();
        *self.identity.lock().expect("identity mutex") = None;
        // Retire the replay record only after every local step succeeded so a
        // failure here can still be retried with the same idempotent operation.
        self.options.secrets.delete(&pending_key)?;
        // Rotation revokes the installation generation, so Cloud reclaimed the
        // old installation's push registration and Live Activity; the local
        // journal must not keep projecting them as registered.
        self.clear_push_state_local();
        Ok(())
    }

    /// Load a rotation record persisted before a previous attempt. A record
    /// for another local identity cannot be replayed and is retired.
    fn load_pending_rotation(
        &self,
        device_id: &str,
    ) -> CoreResult<Option<(String, crate::security::identity::StaticIdentity)>> {
        let key = keys::pending_rotation(device_id);
        let Some(bytes) = self.options.secrets.load(&key)? else {
            return Ok(None);
        };
        let mut stored: PendingRotation = serde_json::from_slice(&zeroize::Zeroizing::new(bytes))
            .map_err(|_| {
            CoreError::Security("pending client rotation state is invalid".into())
        })?;
        if stored.device_id != device_id {
            self.options.secrets.delete(&key)?;
            return Ok(None);
        }
        let identity =
            crate::security::identity::StaticIdentity::from_private_key(&stored.identity_seed)
                .map_err(|_| {
                    CoreError::Security("pending client rotation key is invalid".into())
                })?;
        Ok(Some((std::mem::take(&mut stored.operation_id), identity)))
    }

    #[cfg(any(unix, windows))]
    pub(super) fn admission_revocation_error(
        state: Option<&str>,
        warning: bool,
    ) -> Option<CoreError> {
        match state.and_then(revoked_commands::confirmed_phase) {
            Some("saved") if !warning => Some(CoreError::Revoked),
            Some(_) => Some(CoreError::RevokedRetentionUnverified),
            None => None,
        }
    }
}
