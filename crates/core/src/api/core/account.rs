//! Device identity lifecycle, Cloud session and regional access.

use super::*;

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
        let tls = crate::access::tls::client_config(ca.as_deref(), roots.as_deref(), &[])
            .map_err(CoreError::from)?;
        let provider_tls =
            crate::access::tls::provider_client_config(ca.as_deref(), roots.as_deref())
                .map_err(CoreError::from)?;
        let account = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .use_preconfigured_tls((*tls).clone())
            .build()
            .map_err(|_| CoreError::Unavailable("HTTP client initialization failed".into()))?;
        let access = reqwest::Client::builder()
            .timeout(crate::access::http::DEFAULT_TIMEOUT)
            .user_agent(concat!("whalerein-core/", env!("CARGO_PKG_VERSION")))
            .use_preconfigured_tls((*tls).clone())
            .build()
            .map_err(|_| CoreError::Unavailable("HTTP client initialization failed".into()))?;
        let provider = reqwest::Client::builder()
            .timeout(crate::access::http::DEFAULT_TIMEOUT)
            .user_agent(concat!("whalerein-core/", env!("CARGO_PKG_VERSION")))
            .use_preconfigured_tls((*provider_tls).clone())
            .build()
            .map_err(|_| {
                CoreError::Unavailable("provider HTTP client initialization failed".into())
            })?;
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
        let origin_matches = |permit: &crate::account::native::RegionalPermission| {
            desired_origin.as_deref().is_none_or(|want| {
                permit.access_origin.as_str().trim_end_matches('/') == want.trim_end_matches('/')
            })
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let local = crate::account::native::AccountClient::local_session_and_regional(
            instance,
            &self.options.secrets,
            &identity.device_id,
        )?
        .ok_or(CoreError::AuthenticationRequired)?;
        if let Some(region) = local.regional {
            if region.id == local.id {
                if let Some(permit) = region.permission.as_ref() {
                    if origin_matches(permit) {
                        if permit.is_fresh(now, local.expires) {
                            self.runtime.bind_cloud_session(&region.id);
                            return Ok(Some(region));
                        }
                        if permit.is_usable(now, local.expires) {
                            self.spawn_background_regional_renewal(identity);
                            self.runtime.bind_cloud_session(&region.id);
                            return Ok(Some(region));
                        }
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
            if let Some(region) = local.regional {
                if region.id == local.id
                    && region.permission.as_ref().is_some_and(|permit| {
                        permit.is_fresh(now, local.expires) && origin_matches(permit)
                    })
                {
                    self.runtime.bind_cloud_session(&region.id);
                    return Ok(Some(region));
                }
            }
        }
        let region = self
            .account_client(false)
            .await?
            .regional_session_for_origin(&identity, desired_origin.as_deref())
            .await?;
        if self.cloud_session_id()?.as_deref() != Some(&region.id) {
            return Err(CoreError::AuthenticationRequired);
        }
        self.runtime.bind_cloud_session(&region.id);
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
            .permission
            .as_ref()
            .ok_or(CoreError::AuthenticationRequired)?
            .access_origin
            .clone();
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
                .permission
                .as_ref()
                .ok_or(CoreError::AuthenticationRequired)?
                .access_origin
                .clone();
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
            self.clear_local_pairing_credentials(&config.device_id, _guard.directory(), None)?;
        }
        crate::security::device::forget(&self.options.secrets, &self.options.data_dir)?;
        self.clear_cloud_pairing_material()?;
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
    /// Every Host grant is revoked first, then the Cloud registry is updated.
    pub async fn rotate_device(&self) -> CoreResult<()> {
        if self.instance.is_some() && !self.options.data_dir.is_dir() {
            return Ok(());
        }
        let _guard = self.identity_lock()?;
        self.refresh_regional_state()?;
        let identity = self.device_identity_locked(&_guard)?;
        let account = self.account_client(false).await?;
        let revoke_id = crate::util::random_id(16);
        let state = account
            .revoke_client_installation(&identity.device_id, &revoke_id)
            .await?;
        if state != "revoked" {
            return Err(CoreError::Conflict(
                "client revocation is still pending; retry rotation later".into(),
            ));
        }
        let key = crate::security::identity::StaticIdentity::generate();
        let rotate_id = crate::util::random_id(16);
        let state = account
            .rotate_client_installation(&identity.device_id, &rotate_id, key.public_key())
            .await?;
        if state != "active" {
            return Err(CoreError::ProtocolIncompatible);
        }
        crate::security::device::replace_key(&self.options.secrets, &self.options.data_dir, &key)?;
        self.runtime.revoke();
        self.clear_local_pairing_secrets(&identity.device_id)?;
        self.clear_cloud_pairing_material()?;
        *self.identity.lock().expect("identity mutex") = None;
        Ok(())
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
