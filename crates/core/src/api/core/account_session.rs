//! Native account session and sign-in operations exposed by Core.

use super::{Core, CoreError, CoreResult};

/// Patch only the route fields of one persisted config. Returns true when the
/// Access endpoint moved. A generation older than the persisted fence is
/// ignored; an equal generation may refresh identical endpoints without a
/// reconnect. Callers hold the config lock and persist the patched value.
fn apply_route(
    latest: &mut crate::api::config::PersistedConfig,
    route: &crate::route::HostRoute,
) -> CoreResult<bool> {
    if route.route_generation < latest.route_generation {
        return Ok(false);
    }
    let target_access = crate::api::config::access_origin(&route.https_url)?;
    let target_access = target_access.to_string();
    let target_ws = (!route.ws_url.is_empty())
        .then(|| crate::api::config::canonical_ws_url(&route.ws_url))
        .transpose()?;
    let same_https = crate::api::config::same_access_origin(&latest.access_url, &target_access);
    let same_ws = match (latest.ws_url.as_deref(), target_ws.as_deref()) {
        (None, None) => true,
        (Some(left), Some(right)) => crate::api::config::same_ws_endpoint(left, right),
        _ => false,
    };
    if same_https && same_ws {
        latest.route_generation = latest.route_generation.max(route.route_generation);
        return Ok(false);
    }
    latest.access_url = target_access;
    latest.ws_url = target_ws;
    latest.route_generation = route.route_generation;
    Ok(true)
}

impl Core {
    pub async fn login(
        &self,
        present: impl FnOnce(crate::api::AccountLoginPrompt),
    ) -> CoreResult<crate::api::SignedInAccount> {
        self.account_client(true).await?.login(present).await
    }

    /// End this App session. A false result means remote sign-out is pending.
    ///
    /// Sign-out ends the session only: the Cloud installation, Host grants,
    /// local device identity and cached data stay in place, so a later login
    /// can reuse the existing pairing. Removing the installation is the
    /// explicit device-revocation action.
    pub async fn logout(&self) -> CoreResult<bool> {
        let expected = self.cloud_session_id().ok().flatten();
        match self.account_client(false).await {
            Ok(client) => {
                // Best-effort DELETE while the App-session bearer is still
                // retained; the local journal is dropped either way.
                self.cleanup_push_registration().await;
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
        if current.as_deref() == Some(id) {
            // Revoking the current session ends this installation's Cloud
            // sign-in. Cloud keeps the device push registration on a session
            // revocation and expects the app to clear it on sign-out, so send
            // the DELETE while the App-session bearer is still valid and drop
            // the durable journal before the session is gone.
            self.cleanup_push_registration().await;
        }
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
        if result.is_ok() {
            // A successful bulk sign-out reclaims the workspace's whole push
            // surface on Cloud. The local journal must not outlive it and
            // report a registration that no longer exists.
            self.clear_push_state_local();
        }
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
        let client = self.account_client(false).await?;
        match client.hosts_for_device(device_id.as_deref()).await {
            Ok(hosts) => Ok(hosts),
            Err(CoreError::Revoked) if device_id.is_some() => {
                // Cloud confirmed this local client installation is globally
                // revoked while the current App session is still active.
                // Discard the dead local device identity and stale pairing
                // material so the directory loads cleanly and the next tap
                // pairs with a fresh device identity.
                self.forget_local_device()?;
                self.node_probe.reset();
                client.hosts_for_device(None).await
            }
            Err(error) => Err(error),
        }
    }

    /// Refresh the active Cloud Host's Access route (`access_url` and `ws_url`)
    /// from Central. Returns `Ok(true)` if the Host migrated to a different
    /// Access node and the local config was updated so the next reconnect uses
    /// the new node.
    pub async fn refresh_cloud_host_route(&self, host_id: &str) -> CoreResult<bool> {
        let expected_session = self.current_cloud_session_id()?;
        let hosts = self.account_hosts().await?;
        let Some(route) = hosts
            .into_iter()
            .find(|host| host.host_id == host_id)
            .and_then(|host| host.route)
            .filter(|route| route.usable())
        else {
            return Ok(false);
        };
        let was_running = self.connections.running(host_id).is_some();
        if !self.apply_authoritative_route(expected_session, &route)? {
            return Ok(false);
        }
        self.schedule_redial_after_route_change(host_id, was_running);
        Ok(true)
    }

    /// Apply the authoritative Access route for this profile's own Host from a
    /// `/api/v1/client/hosts` directory response.
    ///
    /// The directory is the control-plane truth for routing. When it names a
    /// different node this retires the stale connection synchronously, resets
    /// the Host's reconnect backoff and dials the new route in the background —
    /// exactly the migration the disconnect-time route refresh performs. A Host
    /// that was not connected is left for its next on-demand connect. Sibling
    /// Hosts in the same Cloud session are untouched. Returns the Host ids whose
    /// persisted route actually migrated.
    pub async fn reconcile_directory_routes(
        &self,
        hosts: &[crate::api::AccountHost],
    ) -> CoreResult<Vec<String>> {
        let Some(config) = self.current_config() else {
            return Ok(Vec::new());
        };
        let host_id = config.host_id;
        let Some(route) = hosts
            .iter()
            .find(|host| host.host_id == host_id)
            .and_then(|host| host.route.as_ref())
            .filter(|route| route.usable())
            .cloned()
        else {
            return Ok(Vec::new());
        };
        let expected_session = self.current_cloud_session_id()?;
        // Read the running fact before the patch retires the handle, exactly as
        // the disconnect-time route refresh does: a Host that was not connected
        // must not be resurrected by a directory pass.
        let was_running = self.connections.running(&host_id).is_some();
        if !self.apply_authoritative_route(expected_session, &route)? {
            return Ok(Vec::new());
        }
        self.schedule_redial_after_route_change(&host_id, was_running);
        Ok(vec![host_id])
    }

    /// Stop a migrated Host's old-route connection and, when it was running,
    /// dial exactly one replacement on the newly persisted route. Sibling Hosts
    /// are untouched and a Host that was already stopped is never resurrected.
    ///
    /// `was_running` is sampled by the caller before applying the route. A
    /// connection that appeared concurrently between the sample and the apply
    /// is also treated as running, so the disconnect cannot strand it.
    fn schedule_redial_after_route_change(&self, host_id: &str, was_running: bool) {
        let running_at_disconnect = was_running || self.connections.running(host_id).is_some();
        self.connections.disconnect(host_id);
        if !running_at_disconnect {
            return;
        }
        self.runtime.reset_reconnect(host_id);
        let core = self.clone();
        let dialed = host_id.to_owned();
        tokio::spawn(async move {
            const RETRY_DELAYS_MS: [u64; 2] = [250, 1_000];
            for (attempt, delay_ms) in std::iter::once(0).chain(RETRY_DELAYS_MS).enumerate() {
                if attempt > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
                if core.runtime.is_revoked() || core.connections.running(&dialed).is_some() {
                    return;
                }
                match core.host_connection(&dialed).await {
                    Ok(_) => return,
                    Err(
                        CoreError::Revoked
                        | CoreError::AuthenticationRequired
                        | CoreError::Unauthorized
                        | CoreError::AuthorityClosed(_)
                        | CoreError::NotPaired
                        | CoreError::NotFound(_),
                    ) => return,
                    Err(_) => continue,
                }
            }
        });
    }

    /// Apply one Central-advertised route to the persisted profile.
    ///
    /// Load, compare and patch under one config lock so a concurrent field
    /// update is never replaced by a stale whole-config copy, and a route
    /// generation older than the persisted fence can never regress it. Returns
    /// true only when the Access route actually moved.
    fn apply_authoritative_route(
        &self,
        expected_session: Option<String>,
        route: &crate::route::HostRoute,
    ) -> CoreResult<bool> {
        // Load, compare and patch under one lock so a concurrent field update is
        // never replaced by a stale whole-config copy, and a route generation
        // that is older than the persisted fence can never regress it.
        let mut guard = self.config.write().expect("config lock");
        if expected_session.is_some() && self.current_cloud_session_id()? != expected_session {
            return Ok(false);
        }
        let Some(mut latest) = guard.clone().or(self.config_store().load()?) else {
            return Ok(false);
        };
        let previous_generation = latest.route_generation;
        let changed = apply_route(&mut latest, route)?;
        if !changed && latest.route_generation == previous_generation {
            return Ok(false);
        }
        self.config_store().save(&latest)?;
        *guard = Some(latest);
        Ok(changed)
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

    /// Whether durable local account state holds a pending native auth
    /// attempt that a previous process left behind. Credential material stays
    /// inside the SecretStore; callers only learn that recovery must run
    /// before starting a new attempt.
    pub async fn cloud_auth_has_pending_attempt(&self) -> CoreResult<bool> {
        match self.account_client(false).await {
            Ok(client) => client.has_pending_auth_attempt(),
            // No account state at all means no pending attempt either.
            Err(CoreError::Unauthorized) => Ok(false),
            Err(error) => Err(error),
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::HostRoute;

    fn route(generation: u64, https_url: &str, ws_url: &str) -> HostRoute {
        HostRoute {
            node_id: format!("node-{generation}"),
            route_generation: generation,
            state: "open".into(),
            directory: "fresh".into(),
            https_url: https_url.into(),
            ws_url: ws_url.into(),
            ..HostRoute::default()
        }
    }

    fn config() -> crate::api::config::PersistedConfig {
        crate::api::config::PersistedConfig::new(
            "https://a/".into(),
            None,
            "h-1".into(),
            "d-1".into(),
        )
    }

    #[test]
    fn an_older_route_generation_never_regresses_the_persisted_route() {
        let mut latest = config();
        latest.route_generation = 9;
        latest.access_url = "https://new/".into();
        latest.ws_url = Some("wss://new/v1/ws".into());
        let host_id = latest.host_id.clone();
        let device_id = latest.device_id.clone();
        assert!(!apply_route(&mut latest, &route(8, "https://old/", "wss://old/v1/ws")).unwrap());
        assert_eq!(latest.access_url, "https://new/");
        assert_eq!(latest.ws_url.as_deref(), Some("wss://new/v1/ws"));
        assert_eq!(latest.route_generation, 9);
        // Non-route fields are untouched.
        assert_eq!(latest.host_id, host_id);
        assert_eq!(latest.device_id, device_id);
    }

    #[test]
    fn a_newer_route_generation_patches_only_route_fields() {
        let mut latest = config();
        latest.host_grant_id = Some("grant-1".into());
        assert!(apply_route(&mut latest, &route(10, "https://b/", "wss://b/v1/ws")).unwrap());
        assert_eq!(latest.access_url, "https://b/");
        assert_eq!(latest.ws_url.as_deref(), Some("wss://b/v1/ws"));
        assert_eq!(latest.route_generation, 10);
        assert_eq!(latest.host_grant_id.as_deref(), Some("grant-1"));
        assert_eq!(latest.host_id, "h-1");
        assert_eq!(latest.device_id, "d-1");
        // The same generation with the same endpoints is not another migration.
        assert!(!apply_route(&mut latest, &route(10, "https://b/", "wss://b/v1/ws")).unwrap());
    }

    #[test]
    fn a_newer_generation_with_identical_endpoints_still_advances_the_fence() {
        let mut latest = config();
        latest.route_generation = 3;
        assert!(!apply_route(&mut latest, &route(4, "https://a/", "")).unwrap());
        assert_eq!(
            latest.route_generation, 4,
            "an older generation must not win a later refresh"
        );
    }

    #[test]
    fn route_origins_are_normalized_and_slashless_endpoints_are_equivalent() {
        let mut latest = config();
        assert!(apply_route(&mut latest, &route(5, "https://b", "wss://b")).unwrap());
        assert_eq!(latest.access_url, "https://b/");
        assert_eq!(latest.ws_url.as_deref(), Some("wss://b/v1/ws"));
        assert_eq!(latest.route_generation, 5);

        // Equivalent spellings are not a route migration and keep the fence.
        assert!(!apply_route(&mut latest, &route(5, "https://b/", "wss://b/v1/ws")).unwrap());
        assert_eq!(latest.access_url, "https://b/");
        assert_eq!(latest.route_generation, 5);

        // A legacy slashless persisted origin still compares against the
        // normalized advertised route without a false migration.
        let mut legacy = config();
        legacy.access_url = "https://a".into();
        legacy.route_generation = 4;
        assert!(!apply_route(&mut legacy, &route(5, "https://a/", "")).unwrap());
        assert_eq!(legacy.route_generation, 5);

        // A path-bearing advertised route is not a valid Access origin.
        let mut latest = config();
        assert!(apply_route(&mut latest, &route(6, "https://b/base", "wss://b")).is_err());
        assert_eq!(latest.access_url, "https://a/");
        assert_eq!(latest.route_generation, 0);
    }
}
