//! Device push and Live Activity registration operations.
//!
//! Core persists the desired registration in the Cloud account secret document
//! and reconciles it with the Cloud push gateway. These entry points are safe
//! no-ops for a Standalone instance or a Cloud instance with no retained App
//! session: a token cannot be attributed to an account then.
//!
//! The returned projection never contains a token; see
//! [`PushRegistrationStatus`].

use super::*;

use crate::api::{LiveActivityRegistrationInput, PushRegistrationInput, PushRegistrationStatus};

impl Core {
    /// Whether this instance talks to the official Cloud account service.
    fn cloud_push_enabled(&self) -> bool {
        self.instance
            .as_ref()
            .is_some_and(|instance| instance.cloud.is_some())
    }

    /// The account client that owns the durable registration journal, when this
    /// instance is a signed-in Cloud client.
    async fn push_account_client(&self) -> Option<crate::account::native::AccountClient> {
        if !self.cloud_push_enabled() {
            return None;
        }
        self.account_client(false).await.ok()
    }

    /// Current content-free push registration projection.
    pub async fn push_registration_status(&self) -> CoreResult<PushRegistrationStatus> {
        match self.push_account_client().await {
            Some(client) => client.push_status(),
            None => Ok(PushRegistrationStatus::default()),
        }
    }

    /// Persist and sync one desired push registration.
    ///
    /// A transport failure is not turned into an error: the journal stays
    /// pending and the next `Resume`/`NetworkRestored`/authoritative shell read
    /// retries it. Invalid input is rejected before anything is stored.
    pub async fn set_push_registration(
        &self,
        input: PushRegistrationInput,
    ) -> CoreResult<PushRegistrationStatus> {
        let Some(client) = self.push_account_client().await else {
            return Ok(PushRegistrationStatus::default());
        };
        let Some(device_id) = self.current_local_device_id() else {
            return Ok(PushRegistrationStatus::default());
        };
        client.set_push_registration(&device_id, Some(input)).await
    }

    /// Drop the desired registration and sync the removal.
    pub async fn clear_push_registration(&self) -> CoreResult<PushRegistrationStatus> {
        let Some(client) = self.push_account_client().await else {
            return Ok(PushRegistrationStatus::default());
        };
        let Some(device_id) = self.current_local_device_id() else {
            return Ok(PushRegistrationStatus::default());
        };
        client.set_push_registration(&device_id, None).await
    }

    /// Bind or unbind the device's focused Live Activity.
    ///
    /// `input.activity_token: None` unbinds the Cloud row without needing the
    /// activity that owned it.
    pub async fn set_live_activity_registration(
        &self,
        input: LiveActivityRegistrationInput,
    ) -> CoreResult<PushRegistrationStatus> {
        let Some(client) = self.push_account_client().await else {
            return Ok(PushRegistrationStatus::default());
        };
        let Some(device_id) = self.current_local_device_id() else {
            return Ok(PushRegistrationStatus::default());
        };
        client
            .set_live_activity_registration(&device_id, "", Some(input))
            .await
    }

    /// Unbind the device's focused Live Activity.
    pub async fn clear_live_activity_registration(&self) -> CoreResult<PushRegistrationStatus> {
        let Some(client) = self.push_account_client().await else {
            return Ok(PushRegistrationStatus::default());
        };
        let Some(device_id) = self.current_local_device_id() else {
            return Ok(PushRegistrationStatus::default());
        };
        client
            .set_live_activity_registration(&device_id, "", None)
            .await
    }

    /// Retry every pending journal leg. Idempotent; safe to call on every
    /// foreground entry or connectivity recovery.
    pub async fn retry_push_registration(&self) -> CoreResult<PushRegistrationStatus> {
        let Some(client) = self.push_account_client().await else {
            return Ok(PushRegistrationStatus::default());
        };
        let Some(device_id) = self.current_local_device_id() else {
            return Ok(PushRegistrationStatus::default());
        };
        client.retry_push_registration(&device_id).await
    }

    /// Best-effort remote cleanup plus local journal drop before the identity
    /// that owned the registration disappears.
    ///
    /// Used by sign-out and device-revocation paths; a transport failure never
    /// blocks the identity transition.
    pub(crate) async fn cleanup_push_registration(&self) {
        if !self.cloud_push_enabled() {
            self.clear_push_state_local();
            return;
        }
        let device_id = self.current_local_device_id();
        match self.account_client(false).await {
            Ok(client) => {
                let _ = client.cleanup_push_registration(device_id.as_deref()).await;
            }
            Err(_) => self.clear_push_state_local(),
        }
    }

    /// Clear the focused Live Activity binding when its Host left this device.
    pub(super) async fn clear_push_live_activity_for_host(&self, host_id: &str) {
        let Some(client) = self.push_account_client().await else {
            return;
        };
        let Some(device_id) = self.current_local_device_id() else {
            return;
        };
        let _ = client
            .clear_live_activity_for_host(&device_id, host_id)
            .await;
    }

    /// Drop the local journal synchronously (forget/revoke paths).
    pub(super) fn clear_push_state_local(&self) {
        let _ = crate::account::native::clear_push_state_now(
            self.instance.as_ref(),
            &self.options.secrets,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn standalone_instances_return_an_empty_projection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("standalone.toml");
        Instance::write(&path, &ClientConfig::new(ClientService::Standalone, "app")).unwrap();
        let core = Core::open(&path, Arc::new(crate::api::MemorySecretStore::new())).unwrap();
        let status = core.push_registration_status().await.unwrap();
        assert!(status.registration.is_none());
        assert!(!status.sync_pending);

        let status = core
            .set_push_registration(PushRegistrationInput {
                platform: crate::api::PushPlatform::Ios,
                bundle_id: "com.whalerein.ios".to_owned(),
                environment: crate::api::PushEnvironment::Sandbox,
                device_token: Some("0011aabb".to_owned()),
                push_to_start_token: None,
                preferences: crate::api::PushPreferences::default(),
            })
            .await
            .unwrap();
        assert!(status.registration.is_none());
        assert!(!status.sync_pending);
        assert!(core
            .clear_push_registration()
            .await
            .unwrap()
            .registration
            .is_none());
        assert!(core
            .retry_push_registration()
            .await
            .unwrap()
            .registration
            .is_none());
        assert!(core
            .clear_live_activity_registration()
            .await
            .unwrap()
            .live_activity
            .is_none());
        core.clear_push_state_local();
    }
}
