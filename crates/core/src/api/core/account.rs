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

    pub(crate) async fn cloud_transport(
        &self,
    ) -> CoreResult<Option<crate::account::native::RegionalSession>> {
        if self.cloud_session_id()?.is_none() {
            return Ok(None);
        }
        let identity = self.device_identity()?;
        let region = self
            .account_client(false)
            .await?
            .regional_session(&identity)
            .await?;
        if self.cloud_session_id()?.as_deref() != Some(&region.id) {
            return Err(CoreError::AuthenticationRequired);
        }
        self.runtime.bind_cloud_session(&region.id);
        Ok(Some(region))
    }

    pub(super) fn regional_access(
        &self,
        base: Url,
        mut region: crate::account::native::RegionalSession,
    ) -> CoreResult<AccessClient> {
        let ca = self.ca_pem();
        let roots = self.platform_roots();
        Ok(AccessClient::with_trust(
            base,
            Some(std::mem::take(&mut region.token)),
            ca.as_deref(),
            roots.as_deref(),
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
        let ca = self.ca_pem();
        let roots = self.platform_roots();
        AccessClient::with_trust(
            base,
            Some(token),
            ca.as_deref(),
            roots.as_deref(),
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
