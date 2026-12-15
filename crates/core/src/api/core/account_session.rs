//! Native account session and sign-in operations exposed by Core.

use super::{Core, CoreError, CoreResult};

impl Core {
    pub async fn login(
        &self,
        present: impl FnOnce(crate::api::AccountLoginPrompt),
    ) -> CoreResult<crate::api::SignedInAccount> {
        self.account_client(true).await?.login(present).await
    }

    /// End this App session. A false result means remote sign-out is pending.
    pub async fn logout(&self) -> CoreResult<bool> {
        let expected = self.cloud_session_id().ok().flatten();
        match self.account_client(false).await {
            Ok(client) => {
                let complete = client.logout().await?;
                self.node_probe.reset();
                self.runtime
                    .disconnect_cloud_session_if(expected.as_deref());
                Ok(complete)
            }
            Err(CoreError::Unauthorized) => Ok(true),
            Err(error) => Err(error),
        }
    }

    /// Inspect the locally retained verified account without network requests or refresh.
    pub fn account_status(&self) -> CoreResult<Option<crate::api::SignedInAccount>> {
        let Some(instance) = &self.instance else {
            return Ok(None);
        };
        crate::account::native::AccountClient::local_status(instance, &self.options.secrets)
    }

    pub async fn cloud_account_sessions(&self) -> CoreResult<Vec<crate::api::AccountSessionInfo>> {
        self.account_client(false).await?.sessions().await
    }

    pub async fn revoke_cloud_account_session(
        &self,
        id: &str,
    ) -> CoreResult<crate::api::AccountSessionState> {
        let current = self.cloud_session_id()?;
        let state = self.account_client(false).await?.revoke_session(id).await?;
        if current.as_deref() == Some(id) {
            self.runtime.disconnect_cloud_session_if(current.as_deref());
        }
        Ok(state)
    }

    pub async fn revoke_all_cloud_account_sessions(
        &self,
    ) -> CoreResult<crate::api::AccountSessionState> {
        let expected = self.cloud_session_id()?;
        let result = self
            .account_client(false)
            .await?
            .revoke_all_sessions()
            .await;
        match self.cloud_session_id() {
            Ok(current) if current == expected => {}
            Ok(_) | Err(CoreError::AuthenticationRequired) => {
                self.runtime
                    .disconnect_cloud_session_if(expected.as_deref());
            }
            Err(error) => return Err(error),
        }
        result
    }

    pub async fn account_hosts(&self) -> CoreResult<Vec<crate::api::AccountHost>> {
        let device_id = if self.options.data_dir.is_dir() {
            crate::security::device::existing_device_id(
                &self.options.secrets,
                &self.options.data_dir,
            )?
        } else {
            None
        };
        self.account_client(false)
            .await?
            .hosts_for_device(device_id.as_deref())
            .await
    }

    /// Refresh the active Cloud Host's Access route (`access_url` and `ws_url`)
    /// from Central. Returns `Ok(true)` if the Host migrated to a different
    /// Access node and the local config was updated so the next reconnect uses
    /// the new node.
    pub async fn refresh_cloud_host_route(&self, host_id: &str) -> CoreResult<bool> {
        let hosts = self.account_hosts().await?;
        let Some(route) = hosts
            .into_iter()
            .find(|host| host.host_id == host_id)
            .and_then(|host| host.route)
            .filter(|route| route.usable())
        else {
            return Ok(false);
        };
        let Some(mut latest) = self.config_store().load()? else {
            return Ok(false);
        };
        let target_ws = (!route.ws_url.is_empty()).then(|| route.ws_url.clone());
        let same_https =
            latest.access_url.trim_end_matches('/') == route.https_url.trim_end_matches('/');
        let same_ws = latest.ws_url == target_ws;
        if same_https && same_ws {
            return Ok(false);
        }
        latest.access_url = route.https_url;
        latest.ws_url = target_ws;
        self.config_store().save(&latest)?;
        *self.config.write().expect("config lock") = Some(latest);
        // Disconnect only the migrated Host so sibling active Hosts in the
        // same Cloud session keep running uninterrupted.
        self.connections.disconnect(host_id);
        Ok(true)
    }

    /// Best-effort background Client->Access latency probe and report to
    /// Central. The per-profile gate enforces a 30-minute cooldown and lets one
    /// probe round run at a time unless `force` is true.
    pub async fn probe_and_report_node_quality(&self, force: bool) -> CoreResult<usize> {
        let Some(guard) = self.node_probe.begin(force) else {
            return Ok(0);
        };
        let Some(device_id) = (if self.options.data_dir.is_dir() {
            crate::security::device::existing_device_id(
                &self.options.secrets,
                &self.options.data_dir,
            )?
        } else {
            None
        }) else {
            return Ok(0);
        };
        let probes = self
            .account_client(false)
            .await?
            .probe_and_report_node_quality(&device_id)
            .await?;
        if probes > 0 {
            guard.mark_reported();
        }
        Ok(probes)
    }

    /// Begin the native iOS authorization-code flow. Core owns the attempt,
    /// PKCE material, Cloud state and local credential material.
    pub async fn cloud_auth_start(&self) -> CoreResult<crate::api::CloudAuthAttempt> {
        self.account_client(true).await?.auth_start().await
    }

    /// Begin the Android authorization-code flow with the pinned local client,
    /// `/api/v1/client/android` routes and the HTTPS App Link callback.
    pub async fn cloud_auth_start_android(&self) -> CoreResult<crate::api::CloudAuthAttempt> {
        self.account_client(true)
            .await?
            .auth_start_platform(crate::api::CloudAuthPlatform::Android)
            .await
    }

    /// Recover a lost exchange response with the pending attempt credential and
    /// the scoped `/me`. Never re-exchanges the authorization code.
    pub async fn cloud_auth_recover(&self) -> CoreResult<crate::api::SignedInAccount> {
        self.account_client(false).await?.auth_recover().await
    }

    /// Complete the exact pending iOS attempt from the callback URL. This is
    /// the only path that binds an account for the native flow.
    pub async fn cloud_auth_complete(
        &self,
        callback_url: &str,
    ) -> CoreResult<crate::api::SignedInAccount> {
        if callback_url.is_empty() || callback_url.len() > 8192 {
            return Err(CoreError::InvalidInput(
                "invalid Cloud sign-in callback".into(),
            ));
        }
        self.account_client(false)
            .await?
            .auth_complete(callback_url)
            .await
    }

    /// Drop the pending iOS attempt. A later callback cannot complete it.
    pub async fn cloud_auth_cancel(&self) -> CoreResult<()> {
        match self.account_client(false).await {
            Ok(client) => client.auth_cancel().await,
            Err(CoreError::Unauthorized) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Refresh the verified Cloud session against Cloud. A revoked or expired
    /// session clears the local active session and reports re-authentication.
    pub async fn refresh_account_status(&self) -> CoreResult<crate::api::SignedInAccount> {
        self.account_client(false).await?.status().await
    }

    /// True when a local sign-out still needs remote confirmation.
    pub fn account_logout_pending(&self) -> CoreResult<bool> {
        crate::account::native::AccountClient::local_logout_pending(&self.options.secrets)
    }

    pub(super) async fn account_client(
        &self,
        create: bool,
    ) -> CoreResult<crate::account::native::AccountClient> {
        let instance = self.instance.as_ref().ok_or(CoreError::Unsupported)?;
        let (account_http, _, _) = self.http_clients()?;
        crate::account::native::AccountClient::for_instance_with_http(
            instance.clone(),
            self.options.secrets.clone(),
            create,
            account_http,
        )
    }
}
