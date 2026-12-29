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

    /// Build a signed-in Cloud Core over a TLS mock plus the live server
    /// handle and its temporary data directory.
    async fn signed_in_cloud_core(
        handler: impl Fn(crate::api::test_support::MockRequest) -> crate::api::test_support::MockResponse
            + Send
            + Sync
            + 'static,
    ) -> (
        Core,
        crate::api::test_support::MockServer,
        tempfile::TempDir,
    ) {
        use crate::account::native::AccountScopeExt;
        use crate::api::test_support::MockServer;

        let (account, ca_pem) = MockServer::start_tls(Arc::new(handler)).await;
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
        core.device_identity().unwrap();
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
        let state = serde_json::json!({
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
        (core, account, root)
    }

    fn ios_push_input() -> PushRegistrationInput {
        PushRegistrationInput {
            platform: crate::api::PushPlatform::Ios,
            bundle_id: "com.whalerein.ios".to_owned(),
            environment: crate::api::PushEnvironment::Sandbox,
            device_token: Some("0011aabb0011aabb0011aabb0011aabb".to_owned()),
            push_to_start_token: None,
            preferences: crate::api::PushPreferences::default(),
        }
    }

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
                device_token: Some("0011aabb0011aabb0011aabb0011aabb".to_owned()),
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
                activity_token: Some("0011aabbccddeeff0011aabbccddeeff".to_owned()),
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

    #[tokio::test]
    async fn revoking_all_account_sessions_drops_the_push_registration() {
        use crate::api::test_support::{MockRequest, MockResponse};
        use serde_json::json;

        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_server = Arc::clone(&calls);
        let handler = move |request: MockRequest| {
            calls_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            if request.path.ends_with("/session-revocations") {
                MockResponse::json(200, &json!({"state": "revoked"}))
            } else {
                MockResponse::empty(204)
            }
        };
        let (core, _account, _root) = signed_in_cloud_core(handler).await;

        let status = core.set_push_registration(ios_push_input()).await.unwrap();
        assert!(
            status.registration_ready,
            "fixture confirms alert registration"
        );

        let state = core.revoke_all_cloud_account_sessions().await.unwrap();
        assert_eq!(state, crate::api::AccountSessionState::Revoked);

        let status = core.push_registration_status().await.unwrap();
        assert!(
            status.registration.is_none(),
            "the revoked workspace's push registration must not survive its session"
        );
        assert!(!status.sync_pending);
        assert!(!status.registration_ready);
        let recorded = calls.lock().unwrap().clone();
        assert!(
            recorded
                .iter()
                .any(|(method, path)| method == "POST" && path.ends_with("/session-revocations")),
            "the bulk revocation request must be the operation that ended the session: {recorded:?}"
        );
    }

    #[tokio::test]
    async fn revoking_the_current_account_session_drops_the_push_registration() {
        use crate::api::test_support::{MockRequest, MockResponse};
        use serde_json::json;

        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_server = Arc::clone(&calls);
        let handler = move |request: MockRequest| {
            calls_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            if request.method == "POST" && request.path.ends_with("/revoke") {
                MockResponse::json(200, &json!({"state": "revoked"}))
            } else {
                MockResponse::empty(204)
            }
        };
        let (core, _account, _root) = signed_in_cloud_core(handler).await;

        let status = core.set_push_registration(ios_push_input()).await.unwrap();
        assert!(
            status.registration_ready,
            "fixture confirms alert registration"
        );
        let current = core
            .cloud_session_id()
            .unwrap()
            .expect("fixture signed-in session");
        assert_eq!(current, "session-1");

        let state = core.revoke_cloud_account_session(&current).await.unwrap();
        assert_eq!(state, crate::api::AccountSessionState::Revoked);

        let status = core.push_registration_status().await.unwrap();
        assert!(
            status.registration.is_none(),
            "revoking the current session signs this installation out and must drop its registration"
        );
        assert!(!status.registration_ready);
        let recorded = calls.lock().unwrap().clone();
        let delete_at = recorded
            .iter()
            .position(|(method, path)| method == "DELETE" && path.ends_with("/push-token"))
            .unwrap_or_else(|| {
                panic!("no DELETE push-token request was sent before revocation: {recorded:?}")
            });
        let revoke_at = recorded
            .iter()
            .position(|(method, path)| method == "POST" && path.ends_with("/revoke"))
            .expect("revocation request");
        assert!(
            delete_at < revoke_at,
            "the DELETE must use the still-valid App session before revocation: {recorded:?}"
        );
    }

    /// Rotation revokes the installation generation; Cloud reclaims its push
    /// rows in the same call path (`OnClientRevoked`), so the local journal
    /// must not keep reporting them as registered.
    #[tokio::test]
    async fn rotating_the_device_drops_the_push_registration() {
        use crate::api::test_support::{MockRequest, MockResponse};
        use serde_json::json;

        let handler = |request: MockRequest| {
            if request.method == "POST" && request.path.ends_with("/keys") {
                MockResponse::json(200, &json!({"state": "active"}))
            } else {
                MockResponse::empty(204)
            }
        };
        let (core, _account, _root) = signed_in_cloud_core(handler).await;

        let status = core.set_push_registration(ios_push_input()).await.unwrap();
        assert!(
            status.registration_ready,
            "fixture confirms alert registration"
        );

        core.rotate_device().await.unwrap();

        let status = core.push_registration_status().await.unwrap();
        assert!(
            status.registration.is_none(),
            "a rotated installation no longer owns the Cloud push registration"
        );
        assert!(!status.registration_ready);
    }

    /// A workspace sign-out or account disable purges Cloud's push rows while
    /// this installation is signed out. Signing in again must not keep
    /// projecting `registration_ready` for a row Cloud no longer has: the
    /// retained journal is re-synced under the new App session so alerts keep
    /// reaching the device and the local fallback stays suppressed.
    #[tokio::test]
    async fn signing_in_again_resyncs_a_registration_retained_across_an_external_sign_out() {
        use crate::api::test_support::{MockRequest, MockResponse};
        use serde_json::json;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        let puts = Arc::new(AtomicUsize::new(0));
        let puts_for_server = Arc::clone(&puts);
        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_server = Arc::clone(&calls);
        let handler = move |request: MockRequest| {
            calls_for_server
                .lock()
                .unwrap()
                .push((request.method.clone(), request.path.clone()));
            let origin = format!("https://{}", request.headers["host"]);
            let expires = (crate::util::now_unix_ms() / 1000 + 600) as u64;
            match (request.method.as_str(), request.path.as_str()) {
                ("PUT", path) if path.ends_with("/push-token") => {
                    puts_for_server.fetch_add(1, Ordering::SeqCst);
                    MockResponse::empty(204)
                }
                ("GET", "/api/v1/client/me") => MockResponse::json(
                    401,
                    &json!({"code": "unauthenticated", "error": "unauthenticated"}),
                ),
                ("POST", "/api/v1/client/sessions/session-1/revoke") => {
                    MockResponse::json(200, &json!({"state": "revoked"}))
                }
                ("POST", "/api/v1/client/login") => MockResponse::json(
                    200,
                    &json!({
                        "verificationUri": format!("{origin}/device"),
                        "userCode": "FIXTURE",
                        "expiresAt": (crate::util::now_unix_ms() / 1000 + 60) as u64,
                        "intervalSeconds": 1,
                    }),
                ),
                ("POST", "/api/v1/client/login/poll") => MockResponse::json(
                    200,
                    &json!({
                        "state": "active",
                        "sessionId": "session-2",
                        "expiresAt": expires,
                        "account": {
                            "id": "account-1",
                            "email": "",
                            "issuer": format!("{origin}/oidc"),
                            "subject": "subject-1",
                        },
                        "workspace": {"id": "workspace-1"},
                    }),
                ),
                _ => MockResponse::empty(404),
            }
        };
        let (core, _account, _root) = signed_in_cloud_core(handler).await;

        let status = core.set_push_registration(ios_push_input()).await.unwrap();
        assert!(
            status.registration_ready,
            "fixture confirms alert registration"
        );
        assert_eq!(puts.load(Ordering::SeqCst), 1);

        // Cloud purged the workspace's push rows when the account was signed
        // out elsewhere; the next authenticated read observes the dead session
        // and Core drops only the local App session, not the retained journal.
        assert!(matches!(
            core.refresh_account_status().await,
            Err(CoreError::AuthenticationRequired)
        ));
        assert!(core.account_status().unwrap().is_none());
        assert_eq!(
            core.push_registration_status()
                .await
                .unwrap()
                .registration
                .map(|registration| registration.bundle_id),
            Some("com.whalerein.ios".to_owned()),
            "the failed session read must keep the durable journal for re-sync"
        );

        core.login(|_| {}).await.unwrap();
        assert_eq!(
            core.cloud_session_id().unwrap().as_deref(),
            Some("session-2")
        );
        let status = core.retry_push_registration().await.unwrap();
        let recorded = calls.lock().unwrap().clone();
        assert_eq!(
            puts.load(Ordering::SeqCst),
            2,
            "signing in again must re-confirm the retained registration with Cloud: {recorded:?}"
        );
        assert!(
            status.registration_ready,
            "the re-synced registration is confirmed under the new session"
        );
        assert!(!status.sync_pending);
    }
}
