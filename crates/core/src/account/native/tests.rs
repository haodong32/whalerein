use super::*;
use crate::api::test_support::{MockResponse, MockServer};
use crate::api::{ClientConfig, ClientService, MemorySecretStore};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn scoped_device_rejections_keep_stable_client_outcomes() {
    let server = MockServer::start(Arc::new(|request| {
        let path = request.path.as_str();
        let status = match path {
            "/device_revoked"
            | "/device_revoked_with_host_scope"
            | "/step_up_required"
            | "/forbidden"
            | "/scope_revoked"
            | "/host_scope_revoked"
            | "/session_scope_revoked"
            | "/device_scope_revoked"
            | "/empty_scope_revoked"
            | "/device_unbound"
            | "/device_mismatch"
            | "/device_not_ready"
            | "/proof_key_changed"
            | "/wrong_host" => 403,
            "/authorization_expired"
            | "/intent_conflict"
            | "/host_ineligible"
            | "/device_quota_exceeded"
            | "/authority_not_ready"
            | "/challenge_expired"
            | "/target_verification_required"
            | "/binding_mismatch"
            | "/target_mismatch" => 409,
            "/missing" => 404,
            "/invalid" => 400,
            "/authority_too_long" => 400,
            "/request_timeout" => 408,
            "/gateway_timeout" => 504,
            _ => 503,
        };
        let body = match path {
            "/device_revoked_with_host_scope" => {
                json!({"code": "device_revoked", "scope": "host"})
            }
            "/host_scope_revoked" => json!({"code": "scope_revoked", "scope": "host"}),
            "/session_scope_revoked" => json!({"code": "scope_revoked", "scope": "session"}),
            "/device_scope_revoked" => json!({"code": "scope_revoked", "scope": "device"}),
            "/empty_scope_revoked" => json!({"code": "scope_revoked", "scope": ""}),
            _ => json!({"code": path.trim_start_matches('/')}),
        };
        MockResponse::json(status, &body)
    }))
    .await;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let client = Client::new();
    for (path, expected) in [
        ("device_revoked", "revoked"),
        ("device_revoked_with_host_scope", "revoked"),
        ("scope_revoked", "revoked"),
        ("device_scope_revoked", "revoked"),
        ("empty_scope_revoked", "revoked"),
        ("host_scope_revoked", "rejected"),
        ("session_scope_revoked", "authentication_required"),
        ("device_unbound", "authentication_required"),
        ("device_mismatch", "authentication_required"),
        ("proof_key_changed", "authentication_required"),
        ("device_not_ready", "unavailable"),
        ("wrong_host", "not_found"),
        ("authority_not_ready", "unavailable"),
        ("authority_too_long", "invalid_argument"),
        ("challenge_expired", "conflict"),
        ("step_up_required", "authentication_required"),
        ("authorization_expired", "authorization_expired"),
        ("intent_conflict", "conflict"),
        ("host_ineligible", "conflict"),
        ("device_quota_exceeded", "device_quota_exceeded"),
        ("target_verification_required", "removal_review_required"),
        ("binding_mismatch", "removal_review_required"),
        ("target_mismatch", "removal_review_required"),
        ("missing", "not_found"),
        ("invalid", "invalid_argument"),
        ("forbidden", "unauthorized"),
        ("outage", "unavailable"),
        ("request_timeout", "timeout"),
        ("gateway_timeout", "timeout"),
    ] {
        let response = client
            .get(server.url().join(path).unwrap())
            .send()
            .await
            .unwrap();
        let error = decode_scoped::<serde_json::Value>(response)
            .await
            .unwrap_err();
        assert_eq!(error.code(), expected, "{path}");
        if matches!(path, "step_up_required" | "authorization_expired") {
            assert_eq!(error.action(), "reauth");
            assert_eq!(error.exit_code(), 4);
            assert_eq!(error.source_layer(), "cloud");
        }
        match path {
            "scope_revoked"
            | "device_revoked"
            | "device_revoked_with_host_scope"
            | "device_scope_revoked"
            | "empty_scope_revoked" => {
                assert_eq!(error.action(), "reauth");
                assert_eq!(error.exit_code(), 4);
            }
            "host_scope_revoked" => {
                assert_eq!(error.action(), "refresh");
                assert_eq!(error.exit_code(), 6);
                assert!(
                    !error.device_authorization_lost(),
                    "a Host-scoped revocation must not look like global device authorization loss"
                );
            }
            "session_scope_revoked" => {
                assert_eq!(error.action(), "reauth");
                assert_eq!(error.exit_code(), 4);
                assert_eq!(error.source_layer(), "cloud");
                assert!(
                    !error.device_authorization_lost(),
                    "a session-scoped rejection must not look like global device authorization loss"
                );
            }
            "device_unbound" | "device_mismatch" | "proof_key_changed" => {
                assert_eq!(error.action(), "reauth");
                assert_eq!(error.exit_code(), 4);
            }
            "device_not_ready" | "authority_not_ready" => {
                assert_eq!(error.action(), "retry");
                assert_eq!(error.exit_code(), 5);
            }
            "wrong_host" => {
                assert_eq!(error.action(), "refresh");
                assert_eq!(error.exit_code(), 3);
            }
            "authority_too_long" => {
                assert_eq!(error.action(), "fix_input");
                assert_eq!(error.exit_code(), 2);
            }
            "challenge_expired" => {
                assert_eq!(error.action(), "refresh");
                assert_eq!(error.exit_code(), 8);
            }
            "target_verification_required" | "binding_mismatch" | "target_mismatch" => {
                // A Host target that cannot be verified can never become
                // verifiable by retrying the removal request.
                assert_eq!(error.action(), "review_in_console");
                assert_eq!(error.exit_code(), 8);
                assert!(!error.is_retryable_transport());
                assert!(
                    error.to_string().contains("console"),
                    "the refusal must name the only native remedy: {error}"
                );
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn rejection_reads_problem_scope_without_losing_status_or_code() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/with_scope" => {
            MockResponse::json(403, &json!({"code": "scope_revoked", "scope": "host"}))
        }
        "/session_scope" => {
            MockResponse::json(403, &json!({"code": "scope_revoked", "scope": "session"}))
        }
        "/device_revoked_host_scope" => {
            MockResponse::json(403, &json!({"code": "device_revoked", "scope": "host"}))
        }
        "/without_scope" => MockResponse::json(403, &json!({"code": "scope_revoked"})),
        "/null_scope" => MockResponse::json(403, &json!({"code": "scope_revoked", "scope": null})),
        _ => MockResponse::json(400, &json!({"message": "no problem code"})),
    }))
    .await;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let client = Client::new();

    let (status, code, scope) = rejection(
        client
            .get(server.url().join("with_scope").unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code.as_deref(), Some("scope_revoked"));
    assert_eq!(scope.as_deref(), Some("host"));

    let (status, code, scope) = rejection(
        client
            .get(server.url().join("session_scope").unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code.as_deref(), Some("scope_revoked"));
    assert_eq!(scope.as_deref(), Some("session"));

    let (status, code, scope) = rejection(
        client
            .get(server.url().join("device_revoked_host_scope").unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(code.as_deref(), Some("device_revoked"));
    assert_eq!(scope.as_deref(), Some("host"));

    for path in ["without_scope", "null_scope"] {
        let (status, code, scope) = rejection(
            client
                .get(server.url().join(path).unwrap())
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(code.as_deref(), Some("scope_revoked"), "{path}");
        assert_eq!(scope, None, "{path}");
    }

    let (status, code, scope) = rejection(
        client
            .get(server.url().join("missing_code").unwrap())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code, None);
    assert_eq!(scope, None);
}

fn native_test_instance(
    root: &std::path::Path,
) -> (Arc<Instance>, Arc<dyn SecretStore>, Arc<MemorySecretStore>) {
    let path = root.join("cloud.toml");
    Instance::write(
        &path,
        &ClientConfig::new(ClientService::WhaleReinCloud, "app"),
    )
    .unwrap();
    let instance = Arc::new(Instance::open(&path).unwrap());
    let backend = Arc::new(MemorySecretStore::new());
    let secrets = Arc::new(crate::api::instance::InstanceSecrets {
        instance: instance.clone(),
        backend: backend.clone(),
    });
    (instance, secrets, backend)
}

async fn native_test_client(
    instance: &Arc<Instance>,
    secrets: &Arc<dyn SecretStore>,
    server: &MockServer,
    create: bool,
) -> AccountClient {
    // Keep the production instance, storage, and file lock. Redirect this
    // test's HTTP requests to the existing loopback provider fixture.
    let mut client = AccountClient::for_instance(instance.clone(), secrets.clone(), create, None)
        .await
        .unwrap();
    client.api = server.url();
    client.issuer = server.url().join("oidc").unwrap();
    client
}

#[tokio::test]
async fn node_candidate_probes_are_bounded_and_report_only_successful_rtts() {
    let reported = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reported_for_server = Arc::clone(&reported);
    let server = MockServer::start(Arc::new(move |request| {
        let origin = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/hub/candidates") => MockResponse::json(
                200,
                &json!({
                    "candidates": [
                        {"nodeId": "node-b", "regionId": "region-1", "httpsUrl": origin},
                        {"nodeId": "node-a", "regionId": "region-1", "httpsUrl": origin},
                        {"nodeId": "bad-scheme", "regionId": "region-1", "httpsUrl": "ftp://example.test"},
                        {"nodeId": "bad-url", "regionId": "region-1", "httpsUrl": "not a url"},
                    ]
                }),
            ),
            ("GET", "/healthz") => MockResponse::empty(200),
            ("POST", "/api/v1/devices/node-probes") => {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or_default();
                assert_eq!(body["deviceId"], "fixture-device");
                reported_for_server
                    .lock()
                    .unwrap()
                    .push(body["probes"].clone());
                MockResponse::empty(204)
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            active: Some(seed_session(&client, "fixture-session")),
            ..AccountState::default()
        })
        .unwrap();

    let candidates = client.fetch_candidate_nodes().await.unwrap();
    assert_eq!(candidates.len(), 4);
    let probes = client.probe_candidate_nodes(&candidates).await;
    assert_eq!(
        probes
            .iter()
            .map(|probe| probe.node_id.as_str())
            .collect::<Vec<_>>(),
        ["node-a", "node-b"],
        "invalid candidates are skipped and results are ordered by node id"
    );
    assert!(probes.iter().all(|probe| probe.rtt_ms >= 1));

    assert_eq!(
        client
            .probe_and_report_node_quality("fixture-device")
            .await
            .unwrap(),
        2
    );
    {
        let reported = reported.lock().unwrap();
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].as_array().unwrap().len(), 2);
    }
    // An empty device or an empty probe set is a no-op, never a Cloud call.
    assert!(client.report_node_probes("", &probes).await.is_ok());
    assert!(client
        .report_node_probes("fixture-device", &[])
        .await
        .is_ok());
}

#[tokio::test]
async fn account_device_flow_denial_expiry_and_cancellation_leave_no_active_session() {
    for outcome in ["denied", "expired", "cancelled"] {
        let cancel = outcome == "cancelled";
        let status = if outcome == "expired" { 410 } else { 401 };
        let server = MockServer::start(Arc::new(move |request| {
            let origin = format!("http://{}", request.headers["host"]);
            match (request.method.as_str(), request.path.as_str()) {
                ("POST", "/api/v1/client/login") => MockResponse::json(
                    200,
                    &json!({
                        "verificationUri": format!("{origin}/device"), "userCode": "ABCD",
                        "expiresAt": unix_now() + 60, "intervalSeconds": 1,
                    }),
                ),
                ("POST", "/api/v1/client/login/poll") => MockResponse::empty(status),
                _ => MockResponse::empty(404),
            }
        }))
        .await;
        let directory = tempfile::tempdir().unwrap();
        let (instance, secrets, _) = native_test_instance(directory.path());
        let client = native_test_client(&instance, &secrets, &server, true).await;
        let (presented, prompt) = tokio::sync::oneshot::channel();
        let login =
            tokio::spawn(
                async move { client.login(|_| assert!(presented.send(()).is_ok())).await },
            );
        prompt.await.unwrap();
        if cancel {
            login.abort();
            assert!(matches!(login.await, Err(error) if error.is_cancelled()));
        } else if outcome == "expired" {
            assert!(matches!(login.await.unwrap(), Err(CoreError::Timeout)));
        } else {
            assert!(matches!(login.await.unwrap(), Err(CoreError::Unauthorized)));
        }
        assert!(
            AccountClient::local_status(&instance, &secrets)
                .unwrap()
                .is_none(),
            "{outcome} issues no usable App session"
        );
        assert!(instance.manifest().unwrap().unwrap().account.is_none());
        assert_eq!(load_state(&secrets).unwrap().attempt.is_some(), cancel);
        assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
    }
}

#[tokio::test]
async fn a_fresh_approved_device_flow_succeeds_after_a_denied_attempt() {
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = polls.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let origin = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/login") => MockResponse::json(
                200,
                &json!({
                    "verificationUri": format!("{origin}/device"), "userCode": "ABCD",
                    "expiresAt": unix_now() + 60, "intervalSeconds": 1,
                }),
            ),
            ("POST", "/api/v1/client/login/poll") => {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    MockResponse::empty(401)
                } else {
                    MockResponse::json(200, &json!({
                        "state": "active", "sessionId": "fresh-session", "expiresAt": unix_now() + 600,
                        "account": {"id":"acct","email":"","issuer":"https://login.whalerein.com/oidc","subject":"subject"},
                        "workspace": {"id":"ws"},
                    }))
                }
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    assert!(matches!(
        client.login(|_| {}).await,
        Err(CoreError::Unauthorized)
    ));
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
    // The same local instance and its device material survive and a fresh
    // authorized attempt succeeds.
    client.login(|_| {}).await.unwrap();
    assert_eq!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .as_deref(),
        Some("fresh-session")
    );
    assert!(instance.manifest().unwrap().unwrap().account.is_some());
    assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
}

#[tokio::test]
async fn device_login_queues_revocation_when_the_issued_session_cannot_be_installed() {
    // Cloud created an App Session for the device flow, but the session the
    // poll returns cannot be installed (expired at arrival, invalid id). The
    // attempt's revocation credential is the only way to sign it out, so the
    // attempt must be retired with a queued revocation instead of leaking a
    // live remote session.
    let server = MockServer::start(Arc::new(move |request| {
        let origin = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/login") => MockResponse::json(
                200,
                &json!({
                    "verificationUri": format!("{origin}/device"), "userCode": "ABCD",
                    "expiresAt": unix_now() + 60, "intervalSeconds": 1,
                }),
            ),
            ("POST", "/api/v1/client/login/poll") => MockResponse::json(
                200,
                &json!({
                    "state": "active", "sessionId": "issued-session",
                    "expiresAt": unix_now().saturating_sub(1),
                    "account": {"id":"acct","email":"","issuer":"https://login.whalerein.com/oidc","subject":"subject"},
                    "workspace": {"id":"ws"},
                }),
            ),
            _ => MockResponse::empty(404),
        }
    }))
    .await;

    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let error = match client.login(|_| {}).await {
        Ok(_) => panic!("an expired issued session must not be installed"),
        Err(error) => error,
    };
    assert!(matches!(error, CoreError::ProtocolIncompatible));

    let stored = load_state(&secrets).unwrap();
    assert!(stored.active.is_none());
    let logout = stored
        .logouts
        .iter()
        .find(|logout| logout.id == "issued-session")
        .expect("the session Cloud issued must be queued for revocation");
    assert!(
        !logout.revocation.is_empty(),
        "the queued revocation carries the attempt revocation credential"
    );
    assert!(
        stored.attempt.is_none(),
        "the consumed attempt is retired after the session was issued"
    );
}

#[tokio::test]
async fn account_device_flow_keeps_separate_credentials_and_retries_signout() {
    let starts = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let revocations = Arc::new(AtomicUsize::new(0));
    let recorded = starts.clone();
    let counted = revocations.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let origin = format!("http://{}", request.headers["host"]);
        let active = || json!({
            "state": "active", "sessionId": "fixture-session", "expiresAt": unix_now() + 600,
            "account": {"id":"acct","email":"","issuer":"https://login.whalerein.com/oidc","subject":"subject"},
            "workspace": {"id":"ws"},
        });
        let bearer_digest = || token_digest(request.headers["authorization"].strip_prefix("Bearer ").unwrap());
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/login") => {
                let body = serde_json::from_slice(&request.body).unwrap();
                *recorded.lock().unwrap() = Some(body);
                MockResponse::json(200, &json!({
                    "verificationUri": format!("{origin}/device"), "userCode": "ABCD",
                    "expiresAt": unix_now() + 60, "intervalSeconds": 1,
                }))
            }
            ("POST", "/api/v1/client/login/poll") => {
                assert_eq!(recorded.lock().unwrap().as_ref().unwrap()["attemptDigest"], bearer_digest());
                let key = recorded.lock().unwrap().as_ref().unwrap()["proofPublicKey"]
                    .as_str()
                    .expect("proof public key")
                    .to_owned();
                assert_eq!(URL_SAFE_NO_PAD.decode(key).unwrap().len(), 32);
                MockResponse::json(200, &active())
            }
            ("GET", "/api/v1/client/me") => {
                assert_eq!(recorded.lock().unwrap().as_ref().unwrap()["credentialDigest"], bearer_digest());
                MockResponse::json(200, &active())
            }
            ("GET", "/api/v1/client/hosts") => {
                assert_eq!(recorded.lock().unwrap().as_ref().unwrap()["credentialDigest"], bearer_digest());
                MockResponse::json(200, &json!({
                    "workspace": {"id": "ws"},
                    "hosts": [{"hostId":"host-a","displayName":"Computer","enrolled":true,"online":false,
                        "route":{"nodeId":"node-b","routeGeneration":9,"state":"open",
                                 "directory":"fresh","httpsUrl":"https://b","wsUrl":"wss://b"}}],
                }))
            }
            ("POST", "/api/v1/client/sessions/fixture-session/revoke") => {
                assert_eq!(recorded.lock().unwrap().as_ref().unwrap()["revocationDigest"], bearer_digest());
                match counted.fetch_add(1, Ordering::SeqCst) {
                    0 => MockResponse::empty(503),
                    1 => MockResponse::json(202, &json!({"state":"pending"})),
                    _ => MockResponse::json(200, &json!({"state":"revoked"})),
                }
            }
            _ => MockResponse::empty(404),
        }
    })).await;

    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let account = client
        .login(|prompt| {
            assert_eq!(prompt.verification_uri.path(), "/device");
            assert_eq!(prompt.user_code, "ABCD");
        })
        .await
        .unwrap();
    assert_eq!(account.workspace.id, "ws");
    client
        .login(|_| panic!("existing session should not prompt"))
        .await
        .unwrap();
    let hosts = client.hosts_for_device(None).await.unwrap();
    assert_eq!(hosts[0].host_id, "host-a");
    let route = hosts[0].route.as_ref().expect("route");
    assert_eq!(route.node_id, "node-b");
    assert_eq!(route.route_generation, 9);
    assert!(route.usable());
    let state = load_state(&secrets).unwrap();
    let session = state.active.unwrap();
    assert!(session.credential != session.revocation);
    assert!(!client.logout().await.unwrap());
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
    assert!(AccountClient::local_logout_pending(&secrets).unwrap());
    assert!(
        !String::from_utf8(secrets.load(ACCOUNT_SESSION).unwrap().unwrap())
            .unwrap()
            .contains(&session.credential)
    );
    drop(client);

    let reopened = native_test_client(&instance, &secrets, &server, false).await;
    assert!(!reopened.logout().await.unwrap());
    assert!(reopened.logout().await.unwrap());
    assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
    assert_eq!(revocations.load(Ordering::SeqCst), 3);
}

fn seed_session(client: &AccountClient, id: &str) -> Session {
    let account = SignedInAccount {
        account: AccountIdentity {
            id: "account".into(),
            email: String::new(),
            subject: "subject".into(),
            issuer: client
                .instance
                .cloud
                .as_ref()
                .unwrap()
                .definition
                .issuer
                .clone()
                .unwrap(),
        },
        workspace: AccountWorkspace {
            id: "workspace".into(),
        },
    };
    client.instance.bind_account(&account.scope()).unwrap();
    Session {
        id: id.into(),
        credential: new_token(),
        revocation: new_token(),
        expires: unix_now() + 600,
        verified: account,
        regional: None,
        proof_key: new_proof_key(),
    }
}

#[tokio::test]
async fn account_regional_permission_proves_device_key_and_keeps_one_token() {
    let device = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let device_key = *device.key.public_key();
    let nonce = [41u8; 32];
    let verification_key =
        whalerein_crypto::HybridPublicKey::try_from(device_key.as_slice()).unwrap();
    let digests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sent = digests.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        match request.path.as_str() {
            "/api/v1/client/session/permission/challenge" => {
                assert_eq!(body["deviceId"], "fixture-device");
                assert_eq!(
                    body["deviceIdentityKey"],
                    URL_SAFE_NO_PAD.encode(device_key)
                );
                sent.lock().unwrap().push(body["credentialDigest"].clone());
                MockResponse::json(
                    200,
                    &json!({
                        "challengeId":"fixture-challenge",
                        "nonce":URL_SAFE_NO_PAD.encode(nonce),
                        "expiresAt":unix_now() + 60,
                    }),
                )
            }
            "/api/v1/client/session/permission" => {
                assert_eq!(body["challengeId"], "fixture-challenge");
                let digest = URL_SAFE_NO_PAD
                    .decode(sent.lock().unwrap().last().unwrap().as_str().unwrap())
                    .unwrap();
                let message = format!(
                    "whalerein/v1/device-session|fixture-challenge|fixture-device|{}|{}",
                    hex::encode(nonce),
                    hex::encode(digest)
                );
                let proof = URL_SAFE_NO_PAD
                    .decode(body["proof"].as_str().unwrap())
                    .unwrap();
                let proof = whalerein_crypto::HybridSignature::try_from(proof.as_slice()).unwrap();
                verification_key.verify(message.as_bytes(), &proof).unwrap();
                MockResponse::json(
                    200,
                    &json!({
                        "region":"fixture-region",
                        "accessOrigin":"https://access.fixture.test",
                        "expiresAt":unix_now() + 45,
                        "permit":"fixture-permit",
                    }),
                )
            }
            "/api/v1/client/sessions/fixture-session/revoke" => MockResponse::empty(503),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let seeded = seed_session(&client, "fixture-session");
    let expected_digest = token_digest(&seeded.credential);
    client
        .save(&AccountState {
            active: Some(seeded),
            ..AccountState::default()
        })
        .unwrap();

    let first = client.regional_session(&device).await.unwrap();
    // Fresh cached permit (45s TTL -> renew_after = now + 30s) must hit cache
    // without issuing a second challenge/permission round-trip.
    let cached = client.regional_session(&device).await.unwrap();
    assert_eq!(first.id, cached.id);
    assert_eq!(first.permit(), cached.permit());
    assert_eq!(digests.lock().unwrap().len(), 1);

    // Advance past renew_after and verify renewal presents the signed permit
    // as the Access credential while still binding the Cloud session credential.
    let mut state = load_state(&secrets).unwrap();
    let permit = state
        .active
        .as_mut()
        .unwrap()
        .regional
        .as_mut()
        .unwrap()
        .permissions
        .get_mut("https://access.fixture.test")
        .unwrap();
    permit.renew_after = unix_now().saturating_sub(1);
    client.save(&state).unwrap();

    let renewed = client.regional_session(&device).await.unwrap();
    assert_eq!(first.id, renewed.id);
    assert_eq!(renewed.permit(), Some("fixture-permit"));
    {
        let seen = digests.lock().unwrap();
        assert_eq!(seen.len(), 2);
        // Both initial issuance and subsequent renewals bind the Cloud session
        // credential (`s.id_hash`), never a separate regional token or prior permit.
        assert_eq!(seen[0], expected_digest);
        assert_eq!(seen[1], expected_digest);
    }
    assert!(!client.logout().await.unwrap());
    assert!(
        AccountClient::local_regional_session(&secrets, Some("fixture-device"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn regional_permission_renew_after_scales_with_server_ttl() {
    let now = 1_700_000_000;
    // 60s server TTL -> 20s lead -> fresh for 40s (never permanently stale).
    let permit_60 = RegionalPermission {
        region: "r".into(),
        revision: 1,
        access_origin: Url::parse("https://access.fixture.test").unwrap(),
        expires_at: now + 60,
        permit: "fixture-permit".into(),
        renew_after: renewal::compute_renew_after(now, now + 60),
    };
    assert_eq!(permit_60.renew_after, now + 40);
    assert!(permit_60.is_fresh(now, now + 3600));
    assert!(permit_60.is_fresh(now + 39, now + 3600));
    assert!(!permit_60.is_fresh(now + 40, now + 3600));
    assert!(permit_60.is_usable(now + 40, now + 3600));
    assert!(permit_60.is_usable(now + 54, now + 3600));
    assert!(!permit_60.is_usable(now + 55, now + 3600));

    // 15m (900s) server TTL -> clamped to 60s lead -> fresh for 14m.
    assert_eq!(renewal::compute_renew_after(now, now + 900), now + 840);
    // Short 20s TTL -> clamped to 10s lead -> fresh for 10s.
    assert_eq!(renewal::compute_renew_after(now, now + 20), now + 10);
}

#[tokio::test]
async fn account_regional_permission_uses_cache_during_outage_and_rejects_stale_authority() {
    let response_kind = Arc::new(AtomicUsize::new(0));
    let server_kind = response_kind.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let kind = server_kind.load(Ordering::SeqCst);
        match request.path.as_str() {
            "/api/v1/client/session/permission/challenge" if kind == 0 => MockResponse::empty(503),
            "/api/v1/client/session/permission/challenge" => {
                let bearer = request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.strip_prefix("Bearer "))
                    .expect("session bearer");
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).expect("challenge json");
                assert_eq!(
                    body["credentialDigest"].as_str(),
                    Some(token_digest(bearer).as_str()),
                    "challenge credentialDigest must bind the Cloud session credential"
                );
                let nonce = if kind == 3 { vec![0; 31] } else { vec![62; 32] };
                MockResponse::json(200, &json!({
                    "challengeId":"fixture-challenge",
                    "nonce": URL_SAFE_NO_PAD.encode(nonce),
                    "expiresAt": unix_now() + 60,
                }))
            }
            // Revision ordering is only meaningful within one origin now that
            // the permit cache is keyed; a reroute installs a new entry.
            "/api/v1/client/session/permission" => MockResponse::json(200, &json!({
                "region":"another-region",
                "accessOrigin": if kind == 2 { "http://access.fixture.test" } else { "https://access.fixture.test" },
                "expiresAt":unix_now()+45,
                "revision":9,
                "permit":"fixture-permit-2",
            })),
            _ => MockResponse::empty(404),
        }
    })).await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let mut active = seed_session(&client, "fixture-session");
    let mut regional = RegionalSession {
        id: active.id.clone(),
        device_id: identity.device_id.clone(),
        permissions: BTreeMap::from([(
            "https://access.fixture.test".into(),
            RegionalPermission {
                region: "current-region".into(),
                revision: 10,
                access_origin: Url::parse("https://access.fixture.test").unwrap(),
                expires_at: unix_now() + 8,
                permit: "fixture-permit".into(),
                renew_after: unix_now().saturating_sub(1),
            },
        )]),
    };
    active.regional = Some(regional.clone());
    client
        .save(&AccountState {
            active: Some(active.clone()),
            ..AccountState::default()
        })
        .unwrap();
    let cached = client.regional_session(&identity).await.unwrap();
    assert_eq!(cached.permission().unwrap().region, "current-region");

    response_kind.store(1, Ordering::SeqCst);
    let renewed = client.regional_session(&identity).await.unwrap();
    assert_eq!(renewed.permission().unwrap().revision, 10);

    for kind in [2, 3] {
        response_kind.store(kind, Ordering::SeqCst);
        assert!(matches!(
            client.regional_session(&identity).await,
            Err(CoreError::ProtocolIncompatible)
        ));
    }
    let other = DeviceIdentity {
        device_id: "other-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    assert!(matches!(
        client.regional_session(&other).await,
        Err(CoreError::Conflict(_))
    ));

    response_kind.store(0, Ordering::SeqCst);
    regional
        .permissions
        .get_mut("https://access.fixture.test")
        .unwrap()
        .expires_at = unix_now().saturating_sub(1);
    active.regional = Some(regional);
    client
        .save(&AccountState {
            active: Some(active.clone()),
            ..AccountState::default()
        })
        .unwrap();
    assert!(matches!(
        client.regional_session(&identity).await,
        Err(CoreError::Unavailable(_))
    ));
    active.expires = unix_now().saturating_sub(1);
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();
    assert!(matches!(
        client.regional_session(&identity).await,
        Err(CoreError::AuthenticationRequired)
    ));
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn account_regional_permission_does_not_return_another_origins_cache_during_outage() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/session/permission/challenge" => MockResponse::empty(503),
        _ => MockResponse::empty(404),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let mut active = seed_session(&client, "fixture-session");
    active.regional = Some(RegionalSession {
        id: active.id.clone(),
        device_id: identity.device_id.clone(),
        permissions: BTreeMap::from([(
            "https://current.fixture.test".into(),
            RegionalPermission {
                region: "current-region".into(),
                revision: 1,
                access_origin: Url::parse("https://current.fixture.test").unwrap(),
                expires_at: unix_now() + 300,
                permit: "fixture-permit".into(),
                renew_after: unix_now().saturating_sub(1),
            },
        )]),
    });
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();

    // The valid cached permit belongs to a different Access origin. A failed
    // renewal for the requested origin must not silently fall back to it.
    let result = client
        .regional_session_for_origin(&identity, Some("https://other.fixture.test"))
        .await;
    assert!(
        matches!(result, Err(CoreError::Unavailable(_))),
        "wrong-origin cached permit was returned during an outage"
    );
}

#[tokio::test]
async fn regional_session_replaces_a_fresh_permit_for_another_access_origin() {
    let server = MockServer::start(Arc::new(|request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        match request.path.as_str() {
            "/api/v1/client/session/permission/challenge" => MockResponse::json(
                200,
                &json!({
                    "challengeId":"fixture-challenge",
                    "nonce":URL_SAFE_NO_PAD.encode([7u8; 32]),
                    "expiresAt":unix_now() + 60,
                }),
            ),
            "/api/v1/client/session/permission" => {
                let origin = body["accessOrigin"]
                    .as_str()
                    .unwrap_or("https://a.fixture.test");
                let (region, revision, permit) = if origin == "https://b.fixture.test" {
                    ("region-b", 3, "permit-b")
                } else {
                    ("region-a", 5, "permit-a")
                };
                MockResponse::json(
                    200,
                    &json!({
                        "region":region,
                        "revision":revision,
                        "accessOrigin":origin,
                        "expiresAt":unix_now() + 300,
                        "permit":permit,
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let active = seed_session(&client, "fixture-session");
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();

    let first = client
        .regional_session_for_origin(&identity, Some("https://a.fixture.test"))
        .await
        .unwrap();
    assert_eq!(first.permit(), Some("permit-a"));

    let second = client
        .regional_session_for_origin(&identity, Some("https://b.fixture.test"))
        .await
        .unwrap();
    assert_eq!(
        second.permit(),
        Some("permit-b"),
        "a fresh permit for another Access origin must not answer the B request"
    );
}

#[tokio::test]
async fn a_permission_challenge_expiry_retries_once_with_a_fresh_challenge() {
    let challenge_calls = Arc::new(AtomicUsize::new(0));
    let permission_calls = Arc::new(AtomicUsize::new(0));
    let seen_challenges = Arc::new(std::sync::Mutex::new(Vec::new()));
    let challenges = challenge_calls.clone();
    let permissions = permission_calls.clone();
    let recorded = seen_challenges.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        match request.path.as_str() {
            "/api/v1/client/session/permission/challenge" => {
                let call = challenges.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(
                    200,
                    &json!({
                        "challengeId": format!("challenge-{call}"),
                        "nonce": URL_SAFE_NO_PAD.encode([9u8; 32]),
                        "expiresAt": unix_now() + 60,
                    }),
                )
            }
            "/api/v1/client/session/permission" => {
                let call = permissions.fetch_add(1, Ordering::SeqCst);
                recorded
                    .lock()
                    .unwrap()
                    .push(body["challengeId"].as_str().unwrap_or_default().to_owned());
                if call == 0 {
                    return MockResponse::json(409, &json!({"code": "challenge_expired"}));
                }
                MockResponse::json(
                    200,
                    &json!({
                        "region": "fixture-region",
                        "accessOrigin": "https://access.fixture.test",
                        "expiresAt": unix_now() + 300,
                        "permit": "fixture-permit",
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let active = seed_session(&client, "fixture-session");
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();

    let session = client
        .regional_session(&identity)
        .await
        .expect("an expired permission challenge must retry once with a fresh challenge");
    assert_eq!(session.permit(), Some("fixture-permit"));
    assert_eq!(challenge_calls.load(Ordering::SeqCst), 2);
    assert_eq!(permission_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *seen_challenges.lock().unwrap(),
        vec!["challenge-0".to_owned(), "challenge-1".to_owned()],
        "the retry must present the fresh challenge, not reuse the expired one"
    );
}

/// One origin's permit must stay usable after another origin is requested.
/// Keying the cache by origin is what makes that structural: the B request
/// neither replaces nor consumes the cached A permit.
#[tokio::test]
async fn regional_permission_cache_keeps_each_origin_after_another_is_requested() {
    let permission_calls = Arc::new(AtomicUsize::new(0));
    let calls = permission_calls.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        match request.path.as_str() {
            "/api/v1/client/session/permission/challenge" => MockResponse::json(
                200,
                &json!({
                    "challengeId":"fixture-challenge",
                    "nonce":URL_SAFE_NO_PAD.encode([8u8; 32]),
                    "expiresAt":unix_now() + 60,
                }),
            ),
            "/api/v1/client/session/permission" => {
                calls.fetch_add(1, Ordering::SeqCst);
                let origin = body["accessOrigin"]
                    .as_str()
                    .unwrap_or("https://a.fixture.test")
                    .to_owned();
                let (region, revision, permit) = if origin == "https://b.fixture.test" {
                    ("region-b", 3, "permit-b")
                } else {
                    ("region-a", 5, "permit-a")
                };
                MockResponse::json(
                    200,
                    &json!({
                        "region":region,
                        "revision":revision,
                        "accessOrigin":origin,
                        "expiresAt":unix_now() + 300,
                        "permit":permit,
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let active = seed_session(&client, "fixture-session");
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();

    let first = client
        .regional_session_for_origin(&identity, Some("https://a.fixture.test"))
        .await
        .unwrap();
    assert_eq!(first.permit(), Some("permit-a"));

    let second = client
        .regional_session_for_origin(&identity, Some("https://b.fixture.test"))
        .await
        .unwrap();
    assert_eq!(second.permit(), Some("permit-b"));

    // Returning to A is a cache hit: B did not replace A.
    let again = client
        .regional_session_for_origin(&identity, Some("https://a.fixture.test"))
        .await
        .unwrap();
    assert_eq!(again.permit(), Some("permit-a"));
    assert_eq!(
        permission_calls.load(Ordering::SeqCst),
        2,
        "a cached permit for A must survive a request for B without renewal"
    );
}

/// A fresh permit for another origin is still not an acceptable answer for a
/// failed renewal: the outage fallback must look up the requested origin.
#[tokio::test]
async fn regional_permission_cache_does_not_answer_another_origin_with_a_fresh_permit() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/session/permission/challenge" => MockResponse::empty(503),
        _ => MockResponse::empty(404),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let mut active = seed_session(&client, "fixture-session");
    active.regional = Some(RegionalSession {
        id: active.id.clone(),
        device_id: identity.device_id.clone(),
        permissions: BTreeMap::from([(
            "https://current.fixture.test".into(),
            RegionalPermission {
                region: "current-region".into(),
                revision: 1,
                access_origin: Url::parse("https://current.fixture.test").unwrap(),
                expires_at: unix_now() + 300,
                permit: "fixture-permit".into(),
                renew_after: unix_now() + 300,
            },
        )]),
    });
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();

    let result = client
        .regional_session_for_origin(&identity, Some("https://other.fixture.test"))
        .await;
    assert!(
        matches!(result, Err(CoreError::Unavailable(_))),
        "a fresh permit for another origin answered a failed renewal"
    );
    let cached = AccountClient::local_regional_session(&secrets, Some("fixture-device")).unwrap();
    assert!(
        cached.as_ref().is_some_and(|session| session
            .permission_for("https://current.fixture.test")
            .is_some()),
        "the unrelated origin's permit must stay cached"
    );
}

/// The per-session permit cache is bounded and evicts deterministically:
/// expired entries first, then the live entry closest to expiry, with ties
/// broken by the smaller origin key.
#[test]
fn regional_permission_cache_is_bounded_with_deterministic_eviction() {
    fn permit(origin: &str, expires_at: u64) -> RegionalPermission {
        RegionalPermission {
            region: "fixture-region".into(),
            revision: 0,
            access_origin: Url::parse(origin).unwrap(),
            expires_at,
            permit: format!("permit-{origin}"),
            renew_after: 0,
        }
    }
    let now = unix_now();
    let mut session = RegionalSession {
        id: "fixture-session".into(),
        device_id: "fixture-device".into(),
        permissions: BTreeMap::new(),
    };
    for index in 0..MAX_REGIONAL_PERMITS {
        session.insert_permission(
            permit(
                &format!("https://origin-{index}.fixture.test"),
                now + 300 + index as u64,
            ),
            now,
        );
    }
    assert_eq!(session.permissions.len(), MAX_REGIONAL_PERMITS);

    // Equivalent spellings of an origin share one entry.
    assert!(session
        .permission_for("HTTPS://ORIGIN-0.FIXTURE.TEST:443/")
        .is_some());

    // A full cache accepts a newer permit and evicts the entry closest to
    // expiry, but never the permit being stored.
    session.insert_permission(permit("https://origin-new.fixture.test", now + 10), now);
    assert_eq!(session.permissions.len(), MAX_REGIONAL_PERMITS);
    assert!(session
        .permission_for("https://origin-new.fixture.test")
        .is_some());
    assert!(session
        .permission_for("https://origin-0.fixture.test")
        .is_none());

    // Expired entries are dropped before any live entry is evicted.
    session.insert_permission(permit("https://origin-old.fixture.test", now - 1), now);
    assert_eq!(session.permissions.len(), MAX_REGIONAL_PERMITS);
    assert!(session
        .permission_for("https://origin-old.fixture.test")
        .is_none());

    // Ties on expiry are broken by the smaller origin key.
    let mut ties = RegionalSession {
        id: "fixture-session".into(),
        device_id: "fixture-device".into(),
        permissions: BTreeMap::from([
            (
                "https://b.fixture.test".into(),
                permit("https://b.fixture.test", now + 50),
            ),
            (
                "https://a.fixture.test".into(),
                permit("https://a.fixture.test", now + 50),
            ),
            (
                "https://c.fixture.test".into(),
                permit("https://c.fixture.test", now + 60),
            ),
            (
                "https://d.fixture.test".into(),
                permit("https://d.fixture.test", now + 70),
            ),
        ]),
    };
    ties.insert_permission(permit("https://e.fixture.test", now + 80), now);
    assert_eq!(ties.permissions.len(), MAX_REGIONAL_PERMITS);
    assert!(ties.permission_for("https://a.fixture.test").is_none());
    assert!(ties.permission_for("https://b.fixture.test").is_some());
}

/// Signing out drops the session that owns the keyed cache, so every origin's
/// permit disappears with it instead of outliving the credential.
#[tokio::test]
async fn sign_out_clears_every_cached_regional_permit() {
    let server = MockServer::start(Arc::new(|request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        match request.path.as_str() {
            "/api/v1/client/session/permission/challenge" => MockResponse::json(
                200,
                &json!({
                    "challengeId":"fixture-challenge",
                    "nonce":URL_SAFE_NO_PAD.encode([6u8; 32]),
                    "expiresAt":unix_now() + 60,
                }),
            ),
            "/api/v1/client/session/permission" => {
                let origin = body["accessOrigin"]
                    .as_str()
                    .unwrap_or("https://a.fixture.test")
                    .to_owned();
                let permit = if origin == "https://b.fixture.test" {
                    "permit-b"
                } else {
                    "permit-a"
                };
                MockResponse::json(
                    200,
                    &json!({
                        "region":"fixture-region",
                        "revision":1,
                        "accessOrigin":origin,
                        "expiresAt":unix_now() + 300,
                        "permit":permit,
                    }),
                )
            }
            "/api/v1/client/sessions/fixture-session/revoke" => {
                MockResponse::json(200, &json!({"state": "revoked"}))
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "fixture-device".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let active = seed_session(&client, "fixture-session");
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();

    for origin in ["https://a.fixture.test", "https://b.fixture.test"] {
        client
            .regional_session_for_origin(&identity, Some(origin))
            .await
            .unwrap();
    }
    let cached = AccountClient::local_regional_session(&secrets, Some("fixture-device")).unwrap();
    let cached = cached.expect("both origins are cached before sign-out");
    assert!(cached.permission_for("https://a.fixture.test").is_some());
    assert!(cached.permission_for("https://b.fixture.test").is_some());

    assert!(client.logout().await.unwrap());
    assert!(
        AccountClient::local_regional_session(&secrets, Some("fixture-device"))
            .unwrap()
            .is_none()
    );
    assert!(
        AccountClient::local_session_and_regional(&instance, &secrets, "fixture-device")
            .unwrap()
            .is_none()
    );
    assert!(load_state(&secrets).unwrap().active.is_none());
}

#[tokio::test]
async fn terminal_revocation_responses_remove_pending_signouts() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/sessions/unauthorized/revoke" => MockResponse::empty(401),
        // The documented idempotent answer for a session row that no longer
        // exists.
        "/api/v1/client/sessions/missing/revoke" => MockResponse::json(
            404,
            &json!({"code": "session_not_found", "message": "session is unavailable"}),
        ),
        "/api/v1/client/sessions/gone/revoke" => MockResponse::empty(410),
        _ => MockResponse::empty(503),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            logouts: ["unauthorized", "missing", "gone", "retry"]
                .into_iter()
                .map(|id| Logout {
                    id: id.into(),
                    revocation: "fixture".into(),
                })
                .collect(),
            ..AccountState::default()
        })
        .unwrap();

    client.retry_remote_signout().await.unwrap();

    let state = load_state(&secrets).unwrap();
    assert_eq!(state.logouts.len(), 1);
    assert_eq!(state.logouts[0].id, "retry");
}

#[tokio::test]
async fn retry_remote_signout_requires_the_documented_not_found_code() {
    // The shared account client treats only a 404 carrying the documented
    // `session_not_found` problem as proof the session is already gone
    // (CA-1/#182). The durable pending-signout retry must not retire its only
    // revocation credential on an unlabelled 404 (wrong base path or a proxy
    // error page): that would leave the remote App session live with nothing
    // left to retry.
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/sessions/known-missing/revoke" => MockResponse::json(
            404,
            &json!({"code": "session_not_found", "message": "session is unavailable"}),
        ),
        "/api/v1/client/sessions/unlabelled-missing/revoke" => {
            MockResponse::json(404, &json!({"error": "not found"}))
        }
        _ => MockResponse::empty(503),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            logouts: ["known-missing", "unlabelled-missing"]
                .into_iter()
                .map(|id| Logout {
                    id: id.into(),
                    revocation: "fixture".into(),
                })
                .collect(),
            ..AccountState::default()
        })
        .unwrap();

    client.retry_remote_signout().await.unwrap();

    let remaining: Vec<String> = load_state(&secrets)
        .unwrap()
        .logouts
        .into_iter()
        .map(|logout| logout.id.clone())
        .collect();
    assert_eq!(
        remaining,
        vec!["unlabelled-missing"],
        "only the documented session_not_found 404 resolves a revocation"
    );
}

#[tokio::test]
async fn retry_remote_signout_accepts_202_revoked_and_keeps_nonterminal_responses_pending() {
    let server = MockServer::start(Arc::new(|request| {
        let id = request
            .path
            .strip_prefix("/api/v1/client/sessions/")
            .and_then(|path| path.strip_suffix("/revoke"))
            .unwrap_or_default();
        match id {
            "ok-200" => MockResponse::json(200, &json!({"state": "revoked"})),
            "accepted-202" => MockResponse::json(202, &json!({"state": "revoked"})),
            "pending-202" => MockResponse::json(202, &json!({"state": "pending"})),
            "unauthorized" => MockResponse::empty(401),
            "missing" => MockResponse::json(404, &json!({"code": "session_not_found"})),
            "unlabelled-missing" => MockResponse::empty(404),
            "failed-500" => MockResponse::empty(500),
            "unavailable-503" => MockResponse::empty(503),
            "malformed-202" => MockResponse::empty(202),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let pending = [
        "ok-200",
        "accepted-202",
        "pending-202",
        "unauthorized",
        "missing",
        "unlabelled-missing",
        "failed-500",
        "unavailable-503",
        "malformed-202",
    ];
    client
        .save(&AccountState {
            logouts: pending
                .into_iter()
                .map(|id| Logout {
                    id: id.into(),
                    revocation: "fixture".into(),
                })
                .collect(),
            ..AccountState::default()
        })
        .unwrap();

    client.retry_remote_signout().await.unwrap();

    let state = load_state(&secrets).unwrap();
    let remaining: Vec<&str> = state
        .logouts
        .iter()
        .map(|logout| logout.id.as_str())
        .collect();
    assert_eq!(
        remaining,
        vec![
            "pending-202",
            "unlabelled-missing",
            "failed-500",
            "unavailable-503",
            "malformed-202"
        ],
        "200/202 revoked, 401/410 and 404 session_not_found are terminal; pending, unlabelled-404, server failures and unreadable 202 bodies stay pending"
    );
}

#[tokio::test]
async fn local_logout_keeps_the_pending_journal_bounded() {
    // The account state blob lives in Keychain/Keystore with tight size
    // limits, so the durable sign-out journal has a hard bound. Every path
    // that moves the active session into the journal must enforce it, not only
    // the login-rejection path.
    let server = MockServer::start(Arc::new(|_| MockResponse::empty(503))).await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let queued: Vec<Logout> = (0..MAX_PENDING_LOGOUTS)
        .map(|index| Logout {
            id: format!("queued-{index}"),
            revocation: "fixture".into(),
        })
        .collect();
    let active = seed_session(&client, "current-session");
    client
        .save(&AccountState {
            active: Some(active),
            logouts: queued,
            ..AccountState::default()
        })
        .unwrap();

    assert!(!client.logout().await.unwrap());

    let state = load_state(&secrets).unwrap();
    assert!(
        state.logouts.len() <= MAX_PENDING_LOGOUTS,
        "the pending sign-out journal grew to {} entries",
        state.logouts.len()
    );
    assert!(
        state
            .logouts
            .iter()
            .any(|logout| logout.id == "current-session"),
        "the newest sign-out must be retained"
    );
}

#[tokio::test]
async fn retry_remote_signout_keeps_pending_logout_when_transport_fails() {
    let server = MockServer::start(Arc::new(|_| MockResponse::empty(503))).await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            logouts: vec![Logout {
                id: "network".into(),
                revocation: "fixture".into(),
            }],
            ..AccountState::default()
        })
        .unwrap();
    server.stop();

    assert!(
        !client.logout().await.unwrap(),
        "a transport failure must not report remote sign-out complete"
    );
    let state = load_state(&secrets).unwrap();
    assert_eq!(state.logouts.len(), 1);
    assert_eq!(state.logouts[0].id, "network");
    assert!(AccountClient::local_logout_pending(&secrets).unwrap());
}

#[tokio::test]
async fn account_signout_status_does_not_clear_a_new_session() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/me" => MockResponse::empty(401),
        "/api/v1/client/sessions/previous-session/revoke" => {
            MockResponse::json(200, &json!({"state":"revoked"}))
        }
        _ => MockResponse::empty(404),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let old = seed_session(&client, "previous-session");
    client
        .save(&AccountState {
            active: Some(old.clone()),
            ..AccountState::default()
        })
        .unwrap();
    assert!(matches!(
        client.status().await,
        Err(CoreError::AuthenticationRequired)
    ));
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
    assert!(AccountClient::local_logout_pending(&secrets).unwrap());

    let active = seed_session(&client, "new-session");
    let mut state = load_state(&secrets).unwrap();
    state.active = Some(active);
    client.save(&state).unwrap();
    let response = client
        .http
        .get(server.url().join("api/v1/client/me").unwrap())
        .send()
        .await
        .unwrap();
    assert!(matches!(
        client.check_active(response, &old.credential).await,
        Err(CoreError::AuthenticationRequired)
    ));
    assert!(!client
        .begin_local_logout(Some("previous-session"))
        .await
        .unwrap());
    client.retry_remote_signout().await.unwrap();
    assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
    assert_eq!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .as_deref(),
        Some("new-session")
    );
}

#[tokio::test]
async fn account_bulk_signout_ambiguous_response_reconciles_local_session() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/session-revocations" => MockResponse::empty(503),
        "/api/v1/client/sessions/current-session/revoke" => {
            MockResponse::json(200, &json!({"state":"revoked"}))
        }
        _ => MockResponse::empty(404),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            active: Some(seed_session(&client, "current-session")),
            ..AccountState::default()
        })
        .unwrap();

    assert!(matches!(
        client.revoke_all_sessions().await,
        Err(CoreError::Unavailable(_))
    ));
    assert!(AccountClient::local_session_id(&instance, &secrets)
        .unwrap()
        .is_none());
    assert!(AccountClient::local_logout_pending(&secrets).unwrap());
    client.retry_remote_signout().await.unwrap();
    assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
}

#[tokio::test]
async fn account_sessions_list_and_revoke_exactly_the_intended_app_session() {
    let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded = calls.clone();
    let revocations = Arc::new(AtomicUsize::new(0));
    let counted = revocations.clone();
    let server = MockServer::start(Arc::new(move |request| {
        recorded
            .lock()
            .unwrap()
            .push(format!("{} {}", request.method, request.path));
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/api/v1/client/sessions") => MockResponse::json(
                200,
                &json!({"sessions": [
                    {"sessionId":"target-session","instanceId":"other-instance","expiresAt":unix_now() + 600,"state":"active"},
                    {"sessionId":"other-session","instanceId":"third-instance","expiresAt":unix_now() + 600,"state":"active"}
                ]}),
            ),
            ("POST", "/api/v1/client/sessions/target-session/revoke") => {
                match counted.fetch_add(1, Ordering::SeqCst) {
                    0 => MockResponse::json(202, &json!({"state":"pending"})),
                    _ => MockResponse::json(200, &json!({"state":"revoked"})),
                }
            }
            ("POST", "/api/v1/client/sessions/current-session/revoke") => {
                MockResponse::json(200, &json!({"state":"revoked"}))
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            active: Some(seed_session(&client, "current-session")),
            ..AccountState::default()
        })
        .unwrap();

    let sessions = client.sessions().await.unwrap();
    let ids: Vec<&str> = sessions
        .iter()
        .map(|session| session.session_id.as_str())
        .collect();
    assert_eq!(ids, vec!["target-session", "other-session"]);
    assert_eq!(sessions[0].state, AccountSessionState::Active);
    assert_eq!(sessions[0].instance_id, "other-instance");

    assert_eq!(
        client.revoke_session("target-session").await.unwrap(),
        AccountSessionState::Pending,
        "a pending regional revocation is reported as pending"
    );
    // The caller's own session is untouched and remains usable.
    assert_eq!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .as_deref(),
        Some("current-session")
    );
    assert_eq!(
        client.revoke_session("target-session").await.unwrap(),
        AccountSessionState::Revoked,
        "the enforced acknowledgement is distinguishable from pending"
    );
    assert_eq!(
        client.revoke_session("current-session").await.unwrap(),
        AccountSessionState::Revoked
    );
    assert!(AccountClient::local_session_id(&instance, &secrets)
        .unwrap()
        .is_none());
    let calls = calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.contains("target-session"))
            .count(),
        2,
        "{calls:?}"
    );
    assert!(
        calls.iter().all(|call| !call.contains("other-session")),
        "an unrelated App session is never revoked: {calls:?}"
    );
    assert!(matches!(
        client.revoke_session("bad/id").await,
        Err(CoreError::InvalidInput(_))
    ));
}

#[test]
fn account_endpoints_reject_untrusted_browser_origins_and_credentials() {
    let issuer = Url::parse("https://issuer.example/oidc").unwrap();
    assert!(same_authority(
        &Url::parse("https://issuer.example/device").unwrap(),
        &issuer
    ));
    for invalid in [
        "https://another.example/device",
        "http://issuer.example/device",
        "https://user@issuer.example/device",
        "https://issuer.example/device#fragment",
    ] {
        assert!(!same_authority(&Url::parse(invalid).unwrap(), &issuer));
    }
}

#[test]
fn configured_origin_requires_explicit_authority_and_strips_base_paths() {
    assert!(matches!(configured_url(None), Err(CoreError::Config(_))));
    assert!(matches!(
        configured_url(Some("")),
        Err(CoreError::Config(_))
    ));
    for raw in [
        "https:///cloud.example.test",
        "https://\\cloud.example.test",
        "https://\\@evil.example",
        "https://cloud.example.test@evil.example",
        "https://cloud.example.test\\base",
        "https://cloud.example.test\t",
        "https://cloud.example.test\n",
    ] {
        assert!(
            matches!(configured_url(Some(raw)), Err(CoreError::Config(_))),
            "accepted ambiguous account origin {raw:?}"
        );
    }
    let origin = configured_url(Some("https://cloud.example.test:8443/base")).unwrap();
    assert_eq!(origin.as_str(), "https://cloud.example.test:8443/");
    assert!(matches!(
        configured_url(Some("http://cloud.example.test")),
        Err(CoreError::Config(_))
    ));
}

// MARK: - Native iOS authorization-code flow

const IOS_TEST_ISSUER: &str = "https://login.whalerein.com/oidc";

fn ios_active_body() -> serde_json::Value {
    json!({
        "state": "active",
        "sessionId": "ios-session",
        "expiresAt": unix_now() + 600,
        "account": {
            "id": "acct-ios",
            "email": "user@example.test",
            "issuer": IOS_TEST_ISSUER,
            "subject": "subject-ios",
        },
        "workspace": {"id": "ws-ios"},
    })
}

#[derive(Default)]
struct IOSFixture {
    produced_state: Option<String>,
    challenge: Option<String>,
    begin: Option<serde_json::Value>,
}

#[tokio::test]
async fn native_ios_begin_and_exchange_create_a_session_and_clear_the_attempt() {
    let fixture = Arc::new(std::sync::Mutex::new(IOSFixture::default()));
    let recorded = fixture.clone();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = exchanges.clone();
    let server = MockServer::start(Arc::new(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                assert_eq!(attempt_id.len(), 32);
                assert!(attempt_id.bytes().all(|byte| byte.is_ascii_hexdigit()));
                assert_eq!(body["codeChallengeMethod"], "S256");
                assert_eq!(body["redirectUri"], "whalerein://auth/callback");
                assert_ne!(body["credentialDigest"], body["revocationDigest"]);
                let state = format!("state-{attempt_id}");
                let mut fixture = recorded.lock().unwrap();
                fixture.challenge = body["codeChallenge"].as_str().map(str::to_owned);
                fixture.begin = Some(body);
                fixture.produced_state = Some(state.clone());
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{IOS_TEST_ISSUER}/auth?client_id=ios&state={state}&code_challenge=x"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/exchange") => {
                counted.fetch_add(1, Ordering::SeqCst);
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let fixture_state = recorded.lock().unwrap();
                assert_eq!(
                    body["attemptId"],
                    fixture_state.begin.as_ref().unwrap()["attemptId"]
                );
                assert_eq!(body["state"], fixture_state.produced_state.clone().unwrap());
                assert_eq!(body["code"], "code-ios");
                assert_eq!(
                    token_digest(body["codeVerifier"].as_str().unwrap()),
                    fixture_state.challenge.clone().unwrap()
                );
                drop(fixture_state);
                MockResponse::json(200, &ios_active_body())
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;

    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let attempt = client.auth_start().await.unwrap();
    assert_eq!(attempt.attempt_id.len(), 32);
    assert!(attempt.url.contains("state="));
    let state = {
        let stored = load_state(&secrets).unwrap();
        let pending = stored.ios.expect("attempt retained");
        assert_eq!(pending.attempt_id, attempt.attempt_id);
        assert!(!pending.verifier.is_empty());
        pending.state.clone()
    };
    assert!(secrets.load(ACCOUNT_SESSION).unwrap().is_some());

    let callback = format!("whalerein://auth/callback?code=code-ios&state={state}");
    let account = client.auth_complete(&callback).await.unwrap();
    assert_eq!(account.account.id, "acct-ios");
    assert_eq!(account.workspace.id, "ws-ios");
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    assert!(load_state(&secrets).unwrap().ios.is_none());
    let (_, proof_key) = local_session_proof(&secrets).unwrap().unwrap();
    let public_key = session_proof_public_key(&proof_key).unwrap();
    assert_eq!(
        fixture.lock().unwrap().begin.as_ref().unwrap()["proofPublicKey"].as_str(),
        Some(public_key.as_str())
    );
    assert_eq!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .as_deref(),
        Some("ios-session")
    );
    let manifest = instance.manifest().unwrap().unwrap();
    assert_eq!(manifest.account.unwrap().workspace, "ws-ios");
    // The callback carried no token and the returned value has none.
    assert!(!serde_json::to_string(&account)
        .unwrap()
        .contains("credential"));
}

/// The native iOS callback exchange is a fresh sign-in too: a push journal
/// confirmed under a previous session must be re-synced instead of reporting
/// `registration_ready` for a Cloud row a workspace sign-out may have purged.
#[tokio::test]
async fn native_ios_sign_in_resyncs_a_retained_push_registration() {
    let server = MockServer::start(Arc::new(|request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap();
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{IOS_TEST_ISSUER}/auth?client_id=ios&state=state-{attempt_id}&code_challenge=x"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/exchange") => MockResponse::json(200, &ios_active_body()),
            _ => MockResponse::empty(404),
        }
    }))
    .await;

    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    // The previous App session was dropped by a 401 (workspace sign-out or
    // account disable); only the confirmed journal remains.
    let scope = format!("{IOS_TEST_ISSUER}\nsubject-ios\nws-ios");
    let stored = json!({
        "active": null,
        "attempt": null,
        "logouts": [],
        "push": {
            "revision": 1,
            "registration": {
                "platform": "ios",
                "bundle_id": "com.whalerein.ios",
                "environment": "sandbox",
                "device_token": "0011aabb0011aabb0011aabb0011aabb",
                "preferences": {
                    "alerts_enabled": true,
                    "approvals_enabled": true,
                    "completion_enabled": true,
                    "live_activities_enabled": true,
                },
            },
            "registration_pending": false,
            "live_activity": null,
            "live_activity_pending": false,
            "account_scope": scope,
        },
    });
    secrets
        .save(ACCOUNT_SESSION, &serde_json::to_vec(&stored).unwrap())
        .unwrap();

    client.auth_start().await.unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    client
        .auth_complete(&callback_with_state(&state))
        .await
        .unwrap();

    let after = load_state(&secrets).unwrap();
    assert_eq!(
        after.active.as_ref().map(|session| session.id.as_str()),
        Some("ios-session")
    );
    let status = client.push_status().unwrap();
    assert!(
        status.registration.is_some(),
        "the retained registration must survive the sign-in for re-sync"
    );
    assert!(
        status.sync_pending,
        "a fresh App session cannot inherit confirmation from the previous one"
    );
    assert!(
        !status.registration_ready,
        "readiness must wait for the re-PUT under the new App session"
    );
}

#[tokio::test]
async fn native_ios_uninstallable_exchange_queues_revocation_of_the_issued_session() {
    // Cloud committed an App Session for this exchange, but the response is not
    // an installable session (a non-active state, or an account binding that
    // does not validate). The attempt holds the only credential that can sign
    // that session out, so dropping the attempt without queueing a revocation
    // leaks a live App Session; the sibling failure paths (binding refusal, a
    // cancelled attempt) all queue it.
    let server = MockServer::start(Arc::new(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap();
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{IOS_TEST_ISSUER}/auth?client_id=ios&state=state-{attempt_id}&code_challenge=x"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/exchange") => {
                let mut body = ios_active_body();
                body["state"] = json!("pending");
                MockResponse::json(200, &body)
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;

    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client.auth_start().await.unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    let error = match client.auth_complete(&callback_with_state(&state)).await {
        Ok(_) => panic!("a non-active exchange must not install a session"),
        Err(error) => error,
    };
    assert!(matches!(error, CoreError::ProtocolIncompatible));

    let stored = load_state(&secrets).unwrap();
    assert!(stored.ios.is_none(), "the unusable attempt is dropped");
    assert!(
        stored.active.is_none(),
        "a non-active exchange establishes no local session"
    );
    let logout = stored
        .logouts
        .iter()
        .find(|logout| logout.id == "ios-session")
        .expect("the session Cloud issued must be queued for revocation");
    assert!(
        !logout.revocation.is_empty(),
        "the queued revocation carries the attempt revocation credential"
    );
}

#[tokio::test]
async fn native_ios_recovery_revokes_a_rejected_issued_session() {
    // Recovery can find that Cloud issued the session while the payload cannot
    // be installed (an unverifiable account binding). The attempt is the only
    // holder of the revocation credential, so recovery must retire it with a
    // queued revocation instead of keeping or dropping a live App Session.
    let server = MockServer::start(Arc::new(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap();
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{IOS_TEST_ISSUER}/auth?client_id=ios&state=state-{attempt_id}&code_challenge=x"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("GET", "/api/v1/client/me") => {
                let mut body = ios_active_body();
                body["account"]["subject"] = json!("");
                MockResponse::json(200, &body)
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;

    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client.auth_start().await.unwrap();
    let error = match client.auth_recover().await {
        Ok(_) => panic!("an unverifiable issued session must not be installed"),
        Err(error) => error,
    };
    assert!(matches!(error, CoreError::ProtocolIncompatible));

    let stored = load_state(&secrets).unwrap();
    assert!(stored.active.is_none());
    let logout = stored
        .logouts
        .iter()
        .find(|logout| logout.id == "ios-session")
        .expect("the rejected issued session must be queued for revocation");
    assert!(!logout.revocation.is_empty());
    assert!(stored.ios.is_none(), "the unrecoverable attempt is retired");
}

#[tokio::test]
async fn native_ios_state_mismatch_never_exchanges_and_keeps_the_real_attempt() {
    let fixture = Arc::new(std::sync::Mutex::new(IOSFixture::default()));
    let recorded = fixture.clone();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = exchanges.clone();
    let server = MockServer::start(Arc::new(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let state = "expected-state".to_owned();
                recorded.lock().unwrap().begin = Some(body);
                recorded.lock().unwrap().produced_state = Some(state.clone());
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!("{IOS_TEST_ISSUER}/auth?state={state}"),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/exchange") => {
                counted.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(200, &ios_active_body())
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client.auth_start().await.unwrap();

    for callback in [
        "whalerein://auth/callback?code=code-ios&state=other-state",
        "whalerein://auth/callback?code=code-ios&state=expected-state&state=other",
        "whalerein://auth/callback?state=expected-state",
        "whalerein://other/callback?code=code-ios&state=expected-state",
        "https://auth/callback?code=code-ios&state=expected-state",
    ] {
        assert!(
            matches!(
                client.auth_complete(callback).await,
                Err(CoreError::Unauthorized)
            ),
            "{callback}"
        );
    }
    assert_eq!(exchanges.load(Ordering::SeqCst), 0);
    assert!(load_state(&secrets).unwrap().ios.is_some());
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());

    let account = client
        .auth_complete("whalerein://auth/callback?code=code-ios&state=expected-state")
        .await
        .unwrap();
    assert_eq!(account.account.id, "acct-ios");
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelling_an_inflight_native_exchange_keeps_the_local_session_closed() {
    let started = Arc::new(tokio::sync::Notify::new());
    let accepted = started.clone();
    let server = MockServer::start(Arc::new(move |request| match request.path.as_str() {
        "/api/v1/client/ios/attempts" => MockResponse::json(
            201,
            &json!({
                "authorizationUrl": format!("{IOS_TEST_ISSUER}/auth?state=expected-state"),
                "expiresAt": unix_now() + 600,
            }),
        ),
        "/api/v1/client/ios/exchange" => {
            accepted.notify_one();
            MockResponse {
                delay_ms: 100,
                ..MockResponse::json(200, &ios_active_body())
            }
        }
        _ => MockResponse::empty(404),
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client.auth_start().await.unwrap();
    let callback = callback_with_state("expected-state");
    let finish = client.auth_complete(&callback);
    tokio::pin!(finish);
    tokio::select! {
        _ = &mut finish => panic!("exchange finished before cancellation"),
        _ = started.notified() => {},
    }

    let (cancelled, completion) = tokio::join!(client.auth_cancel(), &mut finish);

    cancelled.unwrap();
    assert!(matches!(completion, Err(CoreError::Unauthorized)));
    let state = load_state(&secrets).unwrap();
    assert!(state.active.is_none());
    assert!(state.ios.is_none());
    assert_eq!(state.logouts.len(), 1);
}

#[tokio::test]
async fn native_ios_expired_replayed_and_cancelled_callbacks_establish_nothing() {
    let fixture = Arc::new(std::sync::Mutex::new(IOSFixture::default()));
    let recorded = fixture.clone();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = exchanges.clone();
    let server = MockServer::start(Arc::new(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                let state = format!("state-{attempt_id}");
                let mut fixture = recorded.lock().unwrap();
                fixture.begin = Some(body);
                fixture.produced_state = Some(state.clone());
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!("{IOS_TEST_ISSUER}/auth?state={state}"),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/exchange") => {
                counted.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(200, &ios_active_body())
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;

    // Expired attempt: mutate the stored deadline and then present its exact callback.
    let attempt = client.auth_start().await.unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    let mut expired = load_state(&secrets).unwrap();
    let pending = expired.ios.as_mut().unwrap();
    assert_eq!(pending.attempt_id, attempt.attempt_id);
    pending.expires = unix_now() - 1;
    client.save(&expired).unwrap();
    let callback = format!("whalerein://auth/callback?code=code-ios&state={state}");
    assert!(matches!(
        client.auth_complete(&callback).await,
        Err(CoreError::Unauthorized)
    ));
    assert!(load_state(&secrets).unwrap().ios.is_none());

    // Replay: the first exchange succeeds, the second cannot create a session.
    let second = client.auth_start().await.unwrap();
    let state = format!("state-{}", second.attempt_id);
    client
        .auth_complete(&callback_with_state(&state))
        .await
        .unwrap();
    assert!(matches!(
        client.auth_complete(&callback_with_state(&state)).await,
        Err(CoreError::Unauthorized)
    ));
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);

    // Cancellation: a callback that arrives afterwards is rejected.
    let third = client.auth_start().await.unwrap();
    client.auth_cancel().await.unwrap();
    assert!(load_state(&secrets).unwrap().ios.is_none());
    assert!(matches!(
        client
            .auth_complete(&callback_with_state(&format!("state-{}", third.attempt_id)))
            .await,
        Err(CoreError::Unauthorized)
    ));
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
}

#[test]
fn android_redirect_follows_the_cloud_environment() {
    assert_eq!(android_redirect_uri("local"), ANDROID_REDIRECT_URI);
    assert_eq!(
        android_redirect_uri("staging"),
        "https://app.staging.whalerein.com/client/android/callback"
    );
    assert_eq!(
        android_redirect_uri("production"),
        "https://app.whalerein.com/client/android/callback"
    );
    assert_eq!(
        CloudAuthPlatform::Ios.redirect_uri("staging"),
        IOS_REDIRECT_URI
    );

    let staging = Url::parse(android_redirect_uri("staging")).unwrap();
    assert!(CloudAuthPlatform::Android.accepts_callback(&staging, "staging"));
    assert!(!CloudAuthPlatform::Android.accepts_callback(&staging, "production"));
    assert!(!CloudAuthPlatform::Android.accepts_callback(&staging, "local"));
    let insecure = Url::parse("http://app.staging.whalerein.com/client/android/callback").unwrap();
    assert!(!CloudAuthPlatform::Android.accepts_callback(&insecure, "staging"));
    let wrong_path = Url::parse("https://app.staging.whalerein.com/other").unwrap();
    assert!(!CloudAuthPlatform::Android.accepts_callback(&wrong_path, "staging"));
}

fn callback_with_state(state: &str) -> String {
    format!("whalerein://auth/callback?code=code-ios&state={state}")
}

fn android_callback_with_state(state: &str) -> String {
    // The shared test instance resolves to the production environment.
    format!(
        "{}?code=code-android&state={state}",
        android_redirect_uri("production")
    )
}

#[tokio::test]
async fn native_android_uses_android_routes_app_link_and_rejects_other_callbacks() {
    let recorded = Arc::new(std::sync::Mutex::new(IOSFixture::default()));
    let fixture = recorded.clone();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = exchanges.clone();
    let origin = Arc::new(std::sync::Mutex::new(String::new()));
    let server = MockServer::start(Arc::new(move |request| {
        let authority = format!("http://{}", request.headers["host"]);
        *origin.lock().unwrap() = authority.clone();
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/android/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                assert_eq!(body["redirectUri"], android_redirect_uri("production"));
                assert_eq!(body["codeChallengeMethod"], "S256");
                assert!(body["instanceId"]
                    .as_str()
                    .is_some_and(|instance| !instance.is_empty()));
                let state = format!("state-{attempt_id}");
                let mut fixture = fixture.lock().unwrap();
                fixture.begin = Some(body);
                fixture.produced_state = Some(state.clone());
                fixture.challenge = None;
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{authority}/oidc/auth?client_id=android&state={state}"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/android/exchange") => {
                counted.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(200, &ios_active_body())
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let attempt = client
        .auth_start_platform(CloudAuthPlatform::Android)
        .await
        .unwrap();
    assert_eq!(attempt.attempt_id.len(), 32);
    let stored = load_state(&secrets).unwrap();
    let pending = stored.ios.expect("android attempt retained");
    assert_eq!(pending.platform, CloudAuthPlatform::Android);
    let state = pending.state.as_str();

    // iOS, cross-host and fragment callbacks never reach the exchange.
    for callback in [
        format!("whalerein://auth/callback?code=code-android&state={state}"),
        format!("https://evil.example/client/android/callback?code=code-android&state={state}"),
        format!("{ANDROID_REDIRECT_URI}?code=code-android&state={state}&state=other"),
        format!("{ANDROID_REDIRECT_URI}?code=code-android&state=other"),
        format!("{ANDROID_REDIRECT_URI}?code=code-android&state={state}#fragment"),
    ] {
        assert!(
            matches!(
                client.auth_complete(&callback).await,
                Err(CoreError::Unauthorized)
            ),
            "{callback}"
        );
    }
    assert_eq!(exchanges.load(Ordering::SeqCst), 0);
    assert!(load_state(&secrets).unwrap().ios.is_some());

    let account = client
        .auth_complete(&android_callback_with_state(state))
        .await
        .unwrap();
    assert_eq!(account.account.id, "acct-ios");
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    assert!(load_state(&secrets).unwrap().ios.is_none());
    assert_eq!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .as_deref(),
        Some("ios-session")
    );
    // A replayed code cannot establish a second session.
    assert!(matches!(
        client
            .auth_complete(&android_callback_with_state(state))
            .await,
        Err(CoreError::Unauthorized)
    ));
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn native_android_rejects_authorization_url_outside_the_issuer_authority() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/android/attempts" => {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let attempt_id = body["attemptId"].as_str().unwrap();
            MockResponse::json(
                201,
                &json!({
                    "authorizationUrl": format!(
                        "https://untrusted.example/auth?state=state-{attempt_id}"
                    ),
                    "expiresAt": unix_now() + 600,
                }),
            )
        }
        _ => MockResponse::empty(404),
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    assert!(matches!(
        client.auth_start_platform(CloudAuthPlatform::Android).await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert!(load_state(&secrets).unwrap().ios.is_none());
}

#[tokio::test]
async fn native_android_lost_exchange_response_recovers_with_the_original_credential() {
    let recorded = Arc::new(std::sync::Mutex::new(IOSFixture::default()));
    let fixture = recorded.clone();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = exchanges.clone();
    let me_calls = Arc::new(AtomicUsize::new(0));
    let counted_me = me_calls.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let authority = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/android/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                let state = format!("state-{attempt_id}");
                fixture.lock().unwrap().produced_state = Some(state.clone());
                fixture.lock().unwrap().begin = Some(body);
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!("{authority}/oidc/auth?state={state}"),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            // Cloud committed the App Session but the response is lost.
            ("POST", "/api/v1/client/android/exchange") => {
                counted.fetch_add(1, Ordering::SeqCst);
                MockResponse::empty(503)
            }
            ("GET", "/api/v1/client/me") => {
                counted_me.fetch_add(1, Ordering::SeqCst);
                assert!(request.headers.contains_key("authorization"));
                MockResponse::json(
                    200,
                    &json!({
                        "sessionId": "android-session",
                        "expiresAt": unix_now() + 600,
                        "account": {
                            "id": "acct-android",
                            "email": "user@example.test",
                            "issuer": "https://login.whalerein.com/oidc",
                            "subject": "subject-android",
                        },
                        "workspace": {"id": "ws-android"},
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let attempt = client
        .auth_start_platform(CloudAuthPlatform::Android)
        .await
        .unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    let error = match client
        .auth_complete(&android_callback_with_state(&state))
        .await
    {
        Ok(_) => panic!("lost exchange response must not report success"),
        Err(error) => error,
    };
    assert!(matches!(error, CoreError::Unavailable(_)));
    // The pending attempt and its original credential survive.
    let pending = load_state(&secrets).unwrap().ios.expect("attempt retained");
    assert_eq!(pending.attempt_id, attempt.attempt_id);
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);

    let account = client.auth_recover().await.unwrap();
    assert_eq!(account.account.id, "acct-android");
    assert_eq!(account.workspace.id, "ws-android");
    let (_, recovered_proof) = local_session_proof(&secrets).unwrap().unwrap();
    assert!(recovered_proof == pending.proof_key);
    assert_eq!(me_calls.load(Ordering::SeqCst), 1);
    assert!(load_state(&secrets).unwrap().ios.is_none());
    // Recovery never replays the code.
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    assert_eq!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .as_deref(),
        Some("android-session")
    );
}

#[tokio::test]
async fn native_undecodable_exchange_response_preserves_the_pending_attempt() {
    let recorded = Arc::new(std::sync::Mutex::new(IOSFixture::default()));
    let fixture = recorded.clone();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted = exchanges.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let authority = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/android/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                let state = format!("state-{attempt_id}");
                fixture.lock().unwrap().produced_state = Some(state.clone());
                fixture.lock().unwrap().begin = Some(body);
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!("{authority}/oidc/auth?state={state}"),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            // A successful status whose body this client cannot decode: the
            // region may have committed the session, so the attempt must
            // survive for auth_recover.
            ("POST", "/api/v1/client/android/exchange") => {
                counted.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(200, &json!({"unexpected": true}))
            }
            ("GET", "/api/v1/client/me") => MockResponse::json(
                200,
                &json!({
                    "sessionId": "android-session",
                    "expiresAt": unix_now() + 600,
                    "account": {
                        "id": "acct-android",
                        "email": "user@example.test",
                        "issuer": "https://login.whalerein.com/oidc",
                        "subject": "subject-android",
                    },
                    "workspace": {"id": "ws-android"},
                }),
            ),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let attempt = client
        .auth_start_platform(CloudAuthPlatform::Android)
        .await
        .unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    let error = match client
        .auth_complete(&android_callback_with_state(&state))
        .await
    {
        Ok(_) => panic!("an undecodable exchange must not report success"),
        Err(error) => error,
    };
    assert!(matches!(error, CoreError::ProtocolIncompatible));
    let pending = load_state(&secrets).unwrap().ios.expect("attempt retained");
    assert_eq!(pending.attempt_id, attempt.attempt_id);
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);

    let account = client.auth_recover().await.unwrap();
    assert_eq!(account.account.id, "acct-android");
    assert!(load_state(&secrets).unwrap().ios.is_none());
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn native_cross_platform_callback_cannot_consume_the_other_platforms_attempt() {
    let server = MockServer::start(Arc::new(|request| {
        let authority = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/android/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap();
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{authority}/oidc/auth?state=state-{attempt_id}"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap();
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{authority}/oidc/auth?state=state-{attempt_id}"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let android = client
        .auth_start_platform(CloudAuthPlatform::Android)
        .await
        .unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    // An iOS-shaped callback cannot complete the Android attempt even with
    // the exact Android state value.
    assert!(matches!(
        client.auth_complete(&callback_with_state(&state)).await,
        Err(CoreError::Unauthorized)
    ));
    assert!(load_state(&secrets).unwrap().ios.is_some());
    let _ = android;

    let ios = client.auth_start().await.unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    assert_eq!(
        load_state(&secrets).unwrap().ios.unwrap().platform,
        CloudAuthPlatform::Ios
    );
    assert!(matches!(
        client
            .auth_complete(&android_callback_with_state(&state))
            .await,
        Err(CoreError::Unauthorized)
    ));
    assert!(load_state(&secrets).unwrap().ios.is_some());
    let _ = ios;
}

#[tokio::test]
async fn native_ios_wrong_scope_keeps_the_previous_binding_and_never_stores_a_session() {
    let server = MockServer::start(Arc::new(|request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{IOS_TEST_ISSUER}/auth?state=state-{attempt_id}"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/exchange") => {
                let mut body = ios_active_body();
                body["workspace"]["id"] = json!("another-workspace");
                MockResponse::json(200, &body)
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    instance.prepare_runtime().unwrap();
    instance
        .bind_account(&crate::api::instance::AccountScope {
            issuer: IOS_TEST_ISSUER.into(),
            subject: "subject-ios".into(),
            workspace: "ws-ios".into(),
        })
        .unwrap();
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let attempt = client.auth_start().await.unwrap();
    assert!(matches!(
        client
            .auth_complete(&callback_with_state(&format!(
                "state-{}",
                attempt.attempt_id
            )))
            .await,
        Err(CoreError::Conflict(_))
    ));
    assert!(load_state(&secrets).unwrap().ios.is_none());
    assert!(
        AccountClient::local_logout_pending(&secrets).unwrap(),
        "committed remote Cloud session rejected by bind_account must be queued for revocation"
    );
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
    assert_eq!(
        instance
            .manifest()
            .unwrap()
            .unwrap()
            .account
            .unwrap()
            .workspace,
        "ws-ios"
    );
}

#[tokio::test]
async fn native_ios_callback_for_another_instance_cannot_complete_this_attempt() {
    let fixture = Arc::new(std::sync::Mutex::new(IOSFixture::default()));
    let recorded = fixture.clone();
    let server = MockServer::start(Arc::new(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                recorded.lock().unwrap().begin = Some(body);
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!(
                            "{IOS_TEST_ISSUER}/auth?state=state-{attempt_id}"
                        ),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/ios/exchange") => MockResponse::json(200, &ios_active_body()),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let first_root = tempfile::tempdir().unwrap();
    let second_root = tempfile::tempdir().unwrap();
    let (first_instance, first_secrets, _) = native_test_instance(first_root.path());
    let (second_instance, second_secrets, _) = native_test_instance(second_root.path());
    let first = native_test_client(&first_instance, &first_secrets, &server, true).await;
    let second = native_test_client(&second_instance, &second_secrets, &server, true).await;
    let first_attempt = first.auth_start().await.unwrap();
    let second_attempt = second.auth_start().await.unwrap();
    assert_ne!(first_attempt.attempt_id, second_attempt.attempt_id);

    // The first instance's callback (state and attempt id) is presented to
    // the second instance while its own attempt is pending.
    assert!(matches!(
        second
            .auth_complete(&callback_with_state(&format!(
                "state-{}",
                first_attempt.attempt_id
            )))
            .await,
        Err(CoreError::Unauthorized)
    ));
    assert!(load_state(&second_secrets).unwrap().ios.is_some());
    assert!(
        AccountClient::local_status(&second_instance, &second_secrets)
            .unwrap()
            .is_none()
    );

    // The originating instance still completes its own callback.
    first
        .auth_complete(&callback_with_state(&format!(
            "state-{}",
            first_attempt.attempt_id
        )))
        .await
        .unwrap();
    second
        .auth_complete(&callback_with_state(&format!(
            "state-{}",
            second_attempt.attempt_id
        )))
        .await
        .unwrap();
    assert!(load_state(&first_secrets).unwrap().ios.is_none());
    assert!(load_state(&second_secrets).unwrap().ios.is_none());
}

#[tokio::test]
async fn native_ios_begin_rejects_a_provider_url_without_state_or_a_bad_deadline() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let server = MockServer::start(Arc::new(move |request| {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/ios/attempts") => {
                let expires = if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    unix_now() + 600
                } else {
                    // A URL without state or a past deadline is refused
                    // instead of being retained as a usable attempt.
                    unix_now() - 1
                };
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!("{IOS_TEST_ISSUER}/auth?client_id=ios"),
                        "expiresAt": expires,
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    assert!(matches!(
        client.auth_start().await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert!(matches!(
        client.auth_start().await,
        Err(CoreError::ProtocolIncompatible)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(load_state(&secrets).unwrap().ios.is_none());
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
}

#[test]
fn account_session_states_render_the_stable_wire_names() {
    assert_eq!(AccountSessionState::Active.as_str(), "active");
    assert_eq!(AccountSessionState::Pending.as_str(), "pending");
    assert_eq!(AccountSessionState::Revoked.as_str(), "revoked");
}

fn stored_session(id: &str, proof_key: &str) -> Session {
    Session {
        id: id.into(),
        credential: "credential".into(),
        revocation: "revocation".into(),
        expires: unix_now() + 600,
        verified: SignedInAccount {
            account: AccountIdentity {
                id: "account".into(),
                email: String::new(),
                issuer: "https://login.whalerein.com/oidc".into(),
                subject: "subject".into(),
            },
            workspace: AccountWorkspace {
                id: "workspace".into(),
            },
        },
        regional: None,
        proof_key: proof_key.into(),
    }
}

#[test]
fn local_session_proof_requires_an_active_complete_session() {
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    assert_eq!(local_session_proof(&secrets).unwrap(), None);

    let mut state = AccountState {
        active: Some(stored_session("session-1", "proof-key")),
        ..Default::default()
    };
    secrets
        .save(ACCOUNT_SESSION, &serde_json::to_vec(&state).unwrap())
        .unwrap();
    assert_eq!(
        local_session_proof(&secrets).unwrap(),
        Some(("session-1".into(), "proof-key".into()))
    );

    for (id, proof_key) in [("", "proof-key"), ("session-1", "")] {
        state.active = Some(stored_session(id, proof_key));
        secrets
            .save(ACCOUNT_SESSION, &serde_json::to_vec(&state).unwrap())
            .unwrap();
        assert_eq!(local_session_proof(&secrets).unwrap(), None);
    }
}

#[tokio::test]
async fn legacy_session_without_proof_requires_sign_in_without_removing_the_account_binding() {
    let server = MockServer::start(Arc::new(|_| MockResponse::empty(404))).await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let mut legacy = seed_session(&client, "legacy-session");
    let scope = legacy.verified.scope();
    legacy.proof_key.clear();
    client
        .save(&AccountState {
            active: Some(legacy),
            ..Default::default()
        })
        .unwrap();

    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
    assert!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .is_none(),
        "a legacy session without a proof key must not appear signed in"
    );
    assert!(matches!(
        client.status().await,
        Err(CoreError::AuthenticationRequired)
    ));
    assert_eq!(instance.manifest().unwrap().unwrap().account, Some(scope));
}

/// A proof-less legacy session is reported signed out everywhere else, so it
/// must not keep authenticating Cloud account calls with its bearer token.
#[tokio::test]
async fn legacy_session_without_proof_key_cannot_authenticate_account_reads() {
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = requests.clone();
    let server = MockServer::start(Arc::new(move |_request| {
        counted.fetch_add(1, Ordering::SeqCst);
        MockResponse::json(200, &json!({"workspace": {"id": "workspace"}, "hosts": []}))
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let mut legacy = seed_session(&client, "legacy-session");
    legacy.proof_key.clear();
    client
        .save(&AccountState {
            active: Some(legacy),
            ..Default::default()
        })
        .unwrap();

    assert!(matches!(
        client.hosts_for_device(None).await,
        Err(CoreError::AuthenticationRequired)
    ));
    assert!(matches!(
        client.sessions().await,
        Err(CoreError::AuthenticationRequired)
    ));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "a legacy session without a proof key must not send its bearer to Cloud"
    );
}

/// Cached regional permits belong to the session that was signed in. A legacy
/// session without a proof key is treated as signed out, so Access session
/// checks must not keep reporting it as current.
#[tokio::test]
async fn legacy_session_cached_regional_permit_is_not_reported_current() {
    let server = MockServer::start(Arc::new(|_| MockResponse::empty(404))).await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let mut legacy = seed_session(&client, "legacy-session");
    legacy.proof_key.clear();
    legacy.regional = Some(RegionalSession {
        id: legacy.id.clone(),
        device_id: "fixture-device".into(),
        permissions: BTreeMap::from([(
            "https://access.fixture.test".into(),
            RegionalPermission {
                region: "fixture-region".into(),
                revision: 1,
                access_origin: Url::parse("https://access.fixture.test").unwrap(),
                expires_at: unix_now() + 300,
                permit: "fixture-permit".into(),
                renew_after: unix_now() + 300,
            },
        )]),
    });
    client
        .save(&AccountState {
            active: Some(legacy),
            ..Default::default()
        })
        .unwrap();

    assert!(
        AccountClient::local_regional_session(&secrets, Some("fixture-device"))
            .unwrap()
            .is_none(),
        "a legacy session's cached permit must not be reported as current"
    );
}

#[tokio::test]
async fn client_installation_rotation_uses_one_scoped_operation() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(
        String,
        String,
        serde_json::Value,
    )>::new()));
    let recorded = seen.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
        recorded
            .lock()
            .unwrap()
            .push((request.method.clone(), request.path.clone(), body));
        match request.path.as_str() {
            "/api/v1/client/clients/client-1/keys" => {
                MockResponse::json(200, &json!({"state":"active"}))
            }
            "/api/v1/client/clients/client-bad/keys" => {
                MockResponse::json(409, &json!({"code":"intent_conflict"}))
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            active: Some(seed_session(&client, "current-session")),
            ..AccountState::default()
        })
        .unwrap();

    let key = [7u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN];
    assert_eq!(
        client
            .rotate_client_installation("client-1", "rotate-operation", &key)
            .await
            .unwrap(),
        "active"
    );
    assert_eq!(
        client
            .rotate_client_installation("client-bad", "rotate-operation", &key)
            .await
            .unwrap_err()
            .code(),
        "conflict"
    );
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        2,
        "rotation must be one request per attempt: {seen:?}"
    );
    assert!(
        seen.iter().all(|(method, path, body)| {
            method == "POST"
                && path.ends_with("/keys")
                && body.get("retainSession").is_none()
                && body.get("operationId").is_some()
                && body.get("deviceIdentityKey").is_some()
        }),
        "rotation must be a single scoped key operation without a prior revoke/retain mode: {seen:?}"
    );
}

#[tokio::test]
async fn cloud_sign_in_start_maps_rejection_statuses() {
    for (status, expected) in [
        (400, "invalid_argument"),
        (401, "unauthorized"),
        (403, "unauthorized"),
        (404, "protocol_version_incompatible"),
        (405, "protocol_version_incompatible"),
        (408, "timeout"),
        (426, "protocol_version_incompatible"),
        (504, "timeout"),
        (503, "unavailable"),
    ] {
        let server = MockServer::start(Arc::new(move |_request| MockResponse::empty(status))).await;
        let directory = tempfile::tempdir().unwrap();
        let (instance, secrets, _) = native_test_instance(directory.path());
        let client = native_test_client(&instance, &secrets, &server, true).await;
        let error = match client.auth_start().await {
            Ok(_) => panic!("status {status} must not start a Cloud sign-in"),
            Err(error) => error,
        };
        assert_eq!(error.code(), expected, "status {status}");
    }
}

#[tokio::test]
async fn cloud_sign_in_start_maps_the_shared_upgrade_code_before_status() {
    let server = MockServer::start(Arc::new(|_request| {
        MockResponse::json(403, &json!({"code": "client_upgrade_required"}))
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let error = client
        .auth_start()
        .await
        .err()
        .expect("an upgrade code must reject the attempt start");
    assert_eq!(error.code(), "protocol_version_incompatible");
}

#[tokio::test]
async fn account_host_listing_maps_upgrade_and_timeout_responses() {
    for (status, expected) in [
        (408, "timeout"),
        (426, "protocol_version_incompatible"),
        (504, "timeout"),
    ] {
        let server = MockServer::start(Arc::new(move |_request| MockResponse::empty(status))).await;
        let directory = tempfile::tempdir().unwrap();
        let (instance, secrets, _) = native_test_instance(directory.path());
        let client = native_test_client(&instance, &secrets, &server, true).await;
        client
            .save(&AccountState {
                active: Some(seed_session(&client, "fixture-session")),
                ..AccountState::default()
            })
            .unwrap();
        let error = client
            .hosts_for_device(None)
            .await
            .err()
            .expect("host listing must fail");
        assert_eq!(error.code(), expected, "status {status}");
    }
}

#[test]
fn stored_account_state_and_endpoint_configuration_are_validated() {
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    instance.prepare_runtime().unwrap();
    secrets.save(ACCOUNT_SESSION, b"not account state").unwrap();
    let error = local_session_proof(&secrets).unwrap_err();
    assert!(matches!(
        &error,
        CoreError::Security(message) if message.contains("stored account state is invalid")
    ));

    assert!(matches!(configured_url(None), Err(CoreError::Config(_))));
    assert!(matches!(
        configured_url(Some("http://localhost:8080")),
        Err(CoreError::Config(message)) if message.contains("requires HTTPS")
    ));
    assert_eq!(
        configured_url(Some("https://cloud.example"))
            .unwrap()
            .as_str(),
        "https://cloud.example/"
    );
}

#[tokio::test]
async fn account_wide_signout_and_host_listing_reject_foreign_authority() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/session-revocations" => {
            MockResponse::json(403, &json!({"code":"forbidden"}))
        }
        path if path.starts_with("/api/v1/client/hosts") => MockResponse::json(
            200,
            &json!({
                "workspace": {"id": "another-workspace"},
                "hosts": [],
            }),
        ),
        _ => MockResponse::empty(404),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            active: Some(seed_session(&client, "current-session")),
            ..AccountState::default()
        })
        .unwrap();

    let error = client.revoke_all_sessions().await.unwrap_err();
    assert_eq!(error.code(), "unauthorized");
    assert_eq!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .as_deref(),
        Some("current-session"),
        "a definitive rejection leaves the locally active session intact"
    );
    assert!(matches!(
        client.hosts_for_device(Some("device-1")).await,
        Err(CoreError::Unauthorized)
    ));
}

/// A 401 from the account-wide sign-out endpoint means Cloud no longer accepts
/// the retained App session (expired, revoked, or the account was disabled).
/// Keeping that dead session locally would make every retry replay the same
/// refusal; retire it and keep the remote sign-out journal for reconciliation.
#[tokio::test]
async fn account_wide_signout_authentication_loss_retires_the_active_session() {
    let server = MockServer::start(Arc::new(|request| match request.path.as_str() {
        "/api/v1/client/session-revocations" => {
            MockResponse::json(401, &json!({"code":"unauthenticated"}))
        }
        "/api/v1/client/sessions/current-session/revoke" => {
            MockResponse::json(401, &json!({"code":"unauthenticated"}))
        }
        _ => MockResponse::empty(404),
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    client
        .save(&AccountState {
            active: Some(seed_session(&client, "current-session")),
            ..AccountState::default()
        })
        .unwrap();

    let error = client.revoke_all_sessions().await.unwrap_err();
    assert_eq!(error.code(), "authentication_required");
    assert!(
        AccountClient::local_session_id(&instance, &secrets)
            .unwrap()
            .is_none(),
        "a 401 must retire the locally active session"
    );
    assert!(
        AccountClient::local_logout_pending(&secrets).unwrap(),
        "the revoked session remains in the sign-out journal until reconciled"
    );
    client.retry_remote_signout().await.unwrap();
    assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
}

fn login_prompt(expires_at: u64) -> LoginPrompt {
    LoginPrompt {
        user_code: "ABCD".into(),
        verification_uri: Url::parse("http://127.0.0.1/device").unwrap(),
        expires_at,
        interval_seconds: 1,
    }
}

#[tokio::test]
async fn login_restarts_a_legacy_attempt_without_a_bound_proof_key() {
    // A pre-proof-key attempt was created without `proofPublicKey`, so Cloud
    // can never bind a key to the session it creates. Resuming it would install
    // a session whose local key is unknown to Cloud; the attempt must be
    // restarted instead.
    let starts = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
    let recorded = starts.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let origin = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/login") => {
                *recorded.lock().unwrap() = Some(serde_json::from_slice(&request.body).unwrap());
                MockResponse::json(
                    200,
                    &json!({
                        "verificationUri": format!("{origin}/device"),
                        "userCode": "NEW1",
                        "expiresAt": unix_now() + 60,
                        "intervalSeconds": 1,
                    }),
                )
            }
            ("POST", "/api/v1/client/login/poll") => MockResponse::empty(401),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let mut state = load_state(&secrets).unwrap();
    state.attempt = Some(LoginAttempt {
        credential: "legacy-credential".into(),
        revocation: "legacy-revocation".into(),
        token: "legacy-token".into(),
        prompt: Some(login_prompt(unix_now() + 60)),
        proof_key: String::new(),
    });
    client.save(&state).unwrap();

    let (presented, prompt) = tokio::sync::oneshot::channel();
    let login = tokio::spawn(async move {
        client
            .login(|prompt| assert!(presented.send(prompt).is_ok()))
            .await
    });
    let shown = prompt.await.unwrap();
    assert_eq!(shown.user_code, "NEW1");
    assert!(matches!(login.await.unwrap(), Err(CoreError::Unauthorized)));
    let start = starts
        .lock()
        .unwrap()
        .clone()
        .expect("a fresh start request");
    let public_key = start["proofPublicKey"]
        .as_str()
        .expect("the restarted attempt binds a proof key");
    assert_eq!(URL_SAFE_NO_PAD.decode(public_key).unwrap().len(), 32);
    let after = load_state(&secrets).unwrap();
    assert!(after.attempt.is_none());
    assert!(after.active.is_none());
}

#[tokio::test]
async fn login_restarts_an_expired_prompt_attempt_with_fresh_material() {
    let server = MockServer::start(Arc::new(|request| {
        let origin = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/login") => MockResponse::json(
                200,
                &json!({
                    "verificationUri": format!("{origin}/device"),
                    "userCode": "ABCD",
                    "expiresAt": unix_now() + 60,
                    "intervalSeconds": 1,
                }),
            ),
            ("POST", "/api/v1/client/login/poll") => MockResponse::empty(401),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let mut state = load_state(&secrets).unwrap();
    state.attempt = Some(LoginAttempt {
        credential: "expired-credential".into(),
        revocation: "expired-revocation".into(),
        token: "expired-token".into(),
        prompt: Some(login_prompt(unix_now() - 1)),
        proof_key: String::new(),
    });
    client.save(&state).unwrap();

    let (presented, prompt) = tokio::sync::oneshot::channel();
    let login = tokio::spawn(async move {
        client
            .login(|prompt| assert!(presented.send(prompt).is_ok()))
            .await
    });
    let shown = prompt.await.unwrap();
    assert_eq!(shown.verification_uri, server.url().join("device").unwrap());
    assert!(matches!(login.await.unwrap(), Err(CoreError::Unauthorized)));
    assert!(load_state(&secrets).unwrap().attempt.is_none());
}

/// A device-flow sign-in that replaces a pre-proof-key session must not drop
/// the old session's revocation credential: the superseded remote session is
/// queued for sign-out exactly like a replaced native session.
#[tokio::test]
async fn device_login_queues_the_replaced_legacy_session_for_revocation() {
    let revocations = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let recorded = revocations.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let origin = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/login") => MockResponse::json(
                200,
                &json!({
                    "verificationUri": format!("{origin}/device"), "userCode": "ABCD",
                    "expiresAt": unix_now() + 60, "intervalSeconds": 1,
                }),
            ),
            ("POST", "/api/v1/client/login/poll") => MockResponse::json(
                200,
                &json!({
                    "state": "active", "sessionId": "replacement-session",
                    "expiresAt": unix_now() + 600,
                    "account": {"id":"acct","email":"","issuer":IOS_TEST_ISSUER,"subject":"subject"},
                    "workspace": {"id":"workspace"},
                }),
            ),
            ("POST", "/api/v1/client/sessions/legacy-session/revoke") => {
                let bearer = request.headers["authorization"]
                    .strip_prefix("Bearer ")
                    .expect("revocation bearer")
                    .to_owned();
                recorded
                    .lock()
                    .unwrap()
                    .push(("legacy-session".to_owned(), bearer));
                MockResponse::json(200, &json!({"state":"revoked"}))
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let mut legacy = seed_session(&client, "legacy-session");
    let revocation = legacy.revocation.clone();
    legacy.proof_key.clear();
    client
        .save(&AccountState {
            active: Some(legacy),
            ..Default::default()
        })
        .unwrap();

    let account = client.login(|_| {}).await.unwrap();
    assert_eq!(account.workspace.id, "workspace");
    let state = load_state(&secrets).unwrap();
    assert_eq!(
        state.active.as_ref().map(|session| session.id.as_str()),
        Some("replacement-session")
    );
    assert!(
        state
            .logouts
            .iter()
            .any(|logout| logout.id == "legacy-session"),
        "the replaced legacy session must stay queued for revocation"
    );

    client.retry_remote_signout().await.unwrap();
    assert!(load_state(&secrets).unwrap().logouts.is_empty());
    assert_eq!(
        revocations.lock().unwrap().as_slice(),
        &[("legacy-session".to_owned(), revocation)]
    );
}

#[tokio::test]
async fn logout_without_a_session_leaves_no_pending_local_state() {
    let server = MockServer::start(Arc::new(|_| MockResponse::empty(404))).await;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
    assert!(client.logout().await.unwrap());
    assert!(!AccountClient::local_logout_pending(&secrets).unwrap());
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
}

/// Every cached regional permit is a bearer credential for up to its full TTL,
/// so each one must wipe itself when the session drops. The keyed cache
/// container is skipped by the drop derive, but dropping it drops every value,
/// so the credential bound survives the container change.
#[test]
fn regional_permission_and_session_zeroize_on_drop() {
    fn assert_zeroize_on_drop<T: zeroize::ZeroizeOnDrop>() {}
    assert_zeroize_on_drop::<RegionalPermission>();
    assert_zeroize_on_drop::<RegionalSession>();
}

#[tokio::test]
async fn regional_permission_syncs_session_expires_at_and_recovers_stale_local_expiry() {
    let extended_via_permit = unix_now() + 7200;
    let extended_via_me = unix_now() + 14400;
    let directory = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(directory.path());
    let expected_issuer = instance
        .cloud
        .as_ref()
        .unwrap()
        .definition
        .issuer
        .clone()
        .unwrap();
    let server = MockServer::start(Arc::new(move |request| match request.path.as_str() {
        "/api/v1/client/me" => MockResponse::json(
            200,
            &json!({
                "state": "active",
                "sessionId": "fixture-session",
                "expiresAt": extended_via_me,
                "account": {
                    "id": "account",
                    "email": "owner@example.test",
                    "issuer": expected_issuer,
                    "subject": "subject"
                },
                "workspace": {"id": "workspace"}
            }),
        ),
        "/api/v1/client/session/permission/challenge" => MockResponse::json(
            200,
            &json!({
                "challengeId": "challenge-sliding",
                "nonce": URL_SAFE_NO_PAD.encode([7u8; 32]),
                "expiresAt": unix_now() + 60
            }),
        ),
        "/api/v1/client/session/permission" => MockResponse::json(
            200,
            &json!({
                "region": "us-west",
                "accessOrigin": "https://access.fixture.test",
                "expiresAt": unix_now() + 300,
                "sessionExpiresAt": extended_via_permit,
                "revision": 1,
                "permit": "permit-sliding"
            }),
        ),
        _ => MockResponse::empty(404),
    }))
    .await;

    let client = native_test_client(&instance, &secrets, &server, true).await;
    let identity = DeviceIdentity {
        device_id: "device-sliding".into(),
        key: crate::security::StaticIdentity::generate(),
    };
    let mut active = seed_session(&client, "fixture-session");
    active.expires = unix_now() + 60;
    client
        .save(&AccountState {
            active: Some(active),
            ..AccountState::default()
        })
        .unwrap();

    // Permit expiry (now+300) exceeds old local expiry (now+60), but
    // sessionExpiresAt (now+7200) updates local expires before validation.
    let regional = client.regional_session(&identity).await.unwrap();
    assert_eq!(regional.permission().unwrap().permit, "permit-sliding");
    assert_eq!(
        load_state(&secrets).unwrap().active.unwrap().expires,
        extended_via_permit
    );

    // Simulate a locally expired session (e.g. device slept past cached
    // expires); regional_session recovers via `/me` and persists extended_via_me.
    let mut state = load_state(&secrets).unwrap();
    state.active.as_mut().unwrap().expires = unix_now().saturating_sub(10);
    client.save(&state).unwrap();
    let regional = client.regional_session(&identity).await.unwrap();
    assert_eq!(regional.permission().unwrap().permit, "permit-sliding");
    assert_eq!(
        load_state(&secrets).unwrap().active.unwrap().expires,
        extended_via_me
    );
}

// -- Pass 3 Core-Cloud: BUG-039 cold-restart pending attempt -----------------

#[tokio::test]
async fn native_restart_same_platform_start_preserves_pending_attempt_for_recovery() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted_attempts = attempts.clone();
    let exchanges = Arc::new(AtomicUsize::new(0));
    let counted_exchanges = exchanges.clone();
    let me_calls = Arc::new(AtomicUsize::new(0));
    let counted_me = me_calls.clone();
    let server = MockServer::start(Arc::new(move |request| {
        let authority = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/android/attempts") => {
                counted_attempts.fetch_add(1, Ordering::SeqCst);
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                let state = format!("state-{attempt_id}");
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!("{authority}/oidc/auth?state={state}"),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/android/exchange") => {
                counted_exchanges.fetch_add(1, Ordering::SeqCst);
                MockResponse::empty(503)
            }
            ("GET", "/api/v1/client/me") => {
                counted_me.fetch_add(1, Ordering::SeqCst);
                MockResponse::json(
                    200,
                    &json!({
                        "sessionId": "android-session",
                        "expiresAt": unix_now() + 600,
                        "account": {
                            "id": "acct-android",
                            "email": "user@example.test",
                            "issuer": "https://login.whalerein.com/oidc",
                            "subject": "subject-android",
                        },
                        "workspace": {"id": "ws-android"},
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let first = native_test_client(&instance, &secrets, &server, true).await;
    let attempt_a = first
        .auth_start_platform(CloudAuthPlatform::Android)
        .await
        .unwrap();
    let state_a = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    // Cloud committed the session but the exchange response was lost (503).
    assert!(matches!(
        first
            .auth_complete(&android_callback_with_state(&state_a))
            .await,
        Err(CoreError::Unavailable(_))
    ));
    let pending_a = load_state(&secrets)
        .unwrap()
        .ios
        .expect("attempt A retained");
    assert_eq!(pending_a.attempt_id, attempt_a.attempt_id);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    drop(first);

    // Relaunch: a second native client over the same instance/secrets must not
    // overwrite attempt A's credential/revocation pair with a new start.
    let second = native_test_client(&instance, &secrets, &server, true).await;
    let error = match second.auth_start_platform(CloudAuthPlatform::Android).await {
        Ok(_) => panic!("same-platform start must preserve the pending attempt"),
        Err(error) => error,
    };
    assert!(
        matches!(error, CoreError::Conflict(_)),
        "refused start reports conflict, got {error:?}"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "the refused start must not create another Cloud attempt"
    );
    let still_a = load_state(&secrets)
        .unwrap()
        .ios
        .expect("attempt A survives");
    assert_eq!(still_a.attempt_id, attempt_a.attempt_id);

    // The retained credential still recovers the committed session.
    let account = second.auth_recover().await.unwrap();
    assert_eq!(account.account.id, "acct-android");
    assert_eq!(account.workspace.id, "ws-android");
    assert_eq!(me_calls.load(Ordering::SeqCst), 1);
    assert!(load_state(&secrets).unwrap().ios.is_none());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        exchanges.load(Ordering::SeqCst),
        1,
        "recovery never replays the consumed authorization code"
    );
}

#[tokio::test]
async fn native_auth_recover_retires_attempt_when_me_rejects_consumed_credential() {
    let server = MockServer::start(Arc::new(|request| {
        let authority = format!("http://{}", request.headers["host"]);
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/api/v1/client/android/attempts") => {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let attempt_id = body["attemptId"].as_str().unwrap().to_owned();
                let state = format!("state-{attempt_id}");
                MockResponse::json(
                    201,
                    &json!({
                        "authorizationUrl": format!("{authority}/oidc/auth?state={state}"),
                        "expiresAt": unix_now() + 600,
                    }),
                )
            }
            ("POST", "/api/v1/client/android/exchange") => MockResponse::empty(503),
            ("GET", "/api/v1/client/me") => MockResponse::empty(401),
            _ => MockResponse::empty(404),
        }
    }))
    .await;
    let root = tempfile::tempdir().unwrap();
    let (instance, secrets, _) = native_test_instance(root.path());
    let client = native_test_client(&instance, &secrets, &server, true).await;
    let attempt = client
        .auth_start_platform(CloudAuthPlatform::Android)
        .await
        .unwrap();
    let state = load_state(&secrets).unwrap().ios.unwrap().state.clone();
    assert!(matches!(
        client
            .auth_complete(&android_callback_with_state(&state))
            .await,
        Err(CoreError::Unavailable(_))
    ));
    assert_eq!(
        load_state(&secrets).unwrap().ios.unwrap().attempt_id,
        attempt.attempt_id
    );
    // `/me` 401/403 proves the attempt credential was consumed/rejected and
    // can never yield a session: recovery retires the durable attempt.
    assert!(matches!(
        client.auth_recover().await,
        Err(CoreError::Unauthorized)
    ));
    assert!(
        load_state(&secrets).unwrap().ios.is_none(),
        "a definitively rejected pending attempt must be retired from durable state"
    );
    assert!(AccountClient::local_status(&instance, &secrets)
        .unwrap()
        .is_none());
}
