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
        let desired = input.activity_token.is_some().then_some(input);
        client
            .set_live_activity_registration(&device_id, "", desired)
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

    #[tokio::test]
    async fn set_live_activity_registration_with_none_token_sends_delete_and_clears_binding() {
        use crate::account::native::AccountScopeExt;
        use crate::api::test_support::{MockRequest, MockResponse, MockServer};
        use serde_json::json;
        use std::sync::Mutex;

        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_server = Arc::clone(&calls);
        let (account, ca_pem) = MockServer::start_tls(Arc::new(move |request: MockRequest| {
            calls_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            MockResponse::empty(204)
        }))
        .await;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("cloud.toml");
        Core::write_config(
            &path,
            &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
        )
        .unwrap();
        let backend = Arc::new(crate::api::MemorySecretStore::new());
        let mut instance = Instance::open(&path).unwrap();
        let issuer = account.url().join("oidc").unwrap().to_string();
        {
            let definition = &mut instance.cloud.as_mut().unwrap().definition;
            definition.api_origin = Some(account.url().to_string());
            definition.issuer = Some(issuer.clone());
        }
        instance.ca_pem = Some(ca_pem);
        let instance = Arc::new(instance);
        let secrets = Arc::new(InstanceSecrets {
            backend,
            instance: Arc::clone(&instance),
        });
        let core = Core::from_parts(
            CoreOptions {
                data_dir: instance.runtime_dir(),
                secrets: secrets.clone(),
            },
            None,
            Some(Arc::clone(&instance)),
            Arc::default(),
            None,
        );
        core.ensure_instance_state().unwrap();
        let device_id = core.device_identity().unwrap().device_id.clone();
        let signed_in = crate::api::SignedInAccount {
            account: crate::api::AccountIdentity {
                id: "account-1".into(),
                email: String::new(),
                issuer: issuer.clone(),
                subject: "subject-1".into(),
            },
            workspace: crate::api::AccountWorkspace {
                id: "workspace-1".into(),
            },
        };
        instance.bind_account(&signed_in.scope()).unwrap();
        let state = json!({
            "active": {
                "id": "session-1",
                "credential": "credential-1",
                "revocation": "revocation-1",
                "expires": u64::MAX,
                "verified": {
                    "account": {
                        "id": "account-1",
                        "email": "",
                        "issuer": issuer,
                        "subject": "subject-1",
                    },
                    "workspace": {"id": "workspace-1"},
                },
                "regional": null,
                "proof_key": "proof",
            },
            "attempt": null,
            "logouts": [],
        });
        secrets
            .save("cloud-app-session", &serde_json::to_vec(&state).unwrap())
            .unwrap();

        let route_key = "a".repeat(32);
        let bound = core
            .set_live_activity_registration(LiveActivityRegistrationInput {
                host_id: "host-1".to_owned(),
                route_key: route_key.clone(),
                activity_token: Some("0011aabb".to_owned()),
                started_at_unix_ms: 1_000,
            })
            .await
            .unwrap();
        assert!(bound.live_activity.is_some());
        assert!(!bound.sync_pending);

        let unbound = core
            .set_live_activity_registration(LiveActivityRegistrationInput {
                host_id: "host-1".to_owned(),
                route_key,
                activity_token: None,
                started_at_unix_ms: 1_000,
            })
            .await
            .unwrap();
        assert!(unbound.live_activity.is_none());
        assert!(!unbound.sync_pending);

        let expected_path = format!("/api/v1/devices/{device_id}/live-activity");
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                ("PUT".to_owned(), expected_path.clone()),
                ("DELETE".to_owned(), expected_path),
            ]
        );
    }
}
