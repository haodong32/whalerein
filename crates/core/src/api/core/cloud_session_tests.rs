use super::*;
use crate::api::test_support::{FakeHost, MockRequest, MockResponse, MockServer};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use whalerein_proto::{ExternalAuthorization, PairingClaimRequest, PairingPhase};

struct RegionalFixture {
    host: FakeHost,
    drop_finish_reply: bool,
    outcome: &'static str,
    ready_grant_id: String,
    original_operation: Option<String>,
    failed_hello: Option<(String, u16)>,
}

impl RegionalFixture {
    fn handle(&mut self, request: MockRequest) -> MockResponse {
        assert!(request.headers.contains_key("authorization"));
        if request.path == "/v1/enrollments/devices/pairing" {
            #[derive(serde::Deserialize)]
            struct Pairing {
                authorization: ExternalAuthorization,
                claim: PairingClaimRequest,
            }
            let Pairing {
                authorization: scope,
                claim,
            } = serde_json::from_slice(&request.body).unwrap();
            let host_key = hex::encode(self.host.identity.public_key());
            let device_key = hex::encode(&scope.device_public_keys[0]);
            let fields = [
                scope.issuer.as_str(),
                &scope.audience,
                &scope.workspace_id,
                &scope.region_id,
                &scope.enrollment_revision,
                &scope.host_id,
                &scope.device_id,
                &scope.operation_id,
                &host_key,
                &device_key,
            ];
            let hash = crate::util::sha256_hex(
                format!("whalerein/v1/cloud-pairing\n{}", fields.join("\n")).as_bytes(),
            );
            let finishing = claim.phase == PairingPhase::Finish as i32;
            let id = claim.claim_id.clone();
            if let Some((operation, status)) = &self.failed_hello {
                if !finishing && operation == &id {
                    return MockResponse::empty(*status);
                }
            }
            let original_host = std::mem::replace(&mut self.host.host_id, scope.host_id);
            let response = self.host.cloud_pair_claim(claim, &hash);
            self.host.host_id = original_host;
            assert_eq!(response.status, 200);
            if finishing {
                self.original_operation = Some(id);
                if self.drop_finish_reply {
                    return MockResponse::empty(503);
                }
            }
            return response;
        }
        if request
            .path
            .starts_with("/v1/external/hosts/host-1/pairings/")
        {
            assert_eq!(
                request.path.rsplit('/').next(),
                self.original_operation.as_deref()
            );
            if self.outcome == "missing" {
                return MockResponse::empty(404);
            }
            let mut body = json!({"state": self.outcome});
            if self.outcome == "ready" && !self.ready_grant_id.is_empty() {
                body["grantId"] = json!(self.ready_grant_id);
            }
            return MockResponse::json(200, &body);
        }
        if request
            .path
            .starts_with("/v1/external/hosts/host-2/pairings/")
        {
            assert_eq!(
                request.path.rsplit('/').next(),
                self.failed_hello
                    .as_ref()
                    .map(|(operation, _)| operation.as_str())
            );
            return MockResponse::empty(404);
        }
        self.host.handle(request)
    }
}

struct CloudFixture {
    access_origin: Url,
    host_key: Vec<u8>,
    session_number: u64,
    revision: u64,
    logout_requests: u64,
    host_unavailable: bool,
    /// When set, the target-idempotent revoke response returns this existing
    /// durable operation id instead of echoing the request's id.
    revocation_operation: Option<String>,
    /// Operation ids sent to the Host/Device revoke endpoint, in request order.
    revocation_requests: Vec<String>,
    /// Client ids sent to the installation revoke endpoint, in request order.
    client_revocation_requests: Vec<String>,
    /// Session number ended by an accepted installation revocation. Cloud ends
    /// every App session linked to a revoked client installation.
    revoked_session_number: Option<u64>,
    /// Pairing authorization requests fail with 503 while true.
    pairing_unavailable: bool,
    /// Replays of this operation id return Cloud's 409 `intent_conflict`,
    /// modelling a target migration after the operation was authorized.
    replay_conflict_operation: Option<String>,
    /// Pairing authorization reports the installation as globally revoked.
    pairing_device_revoked: bool,
    /// The account is disabled: Cloud revokes App sessions, so every
    /// authenticated route answers 401 `unauthenticated`.
    account_disabled: bool,
    /// Native Host-removal requests fail with 409 and this problem code.
    removal_error: Option<&'static str>,
    /// Client id Cloud reports as this installation in `GET /clients`.
    reported_device_id: Option<String>,
    /// Account host directory advertises the current Access route for `host-1`.
    advertise_host_route: bool,
    /// Client-key rotation attempts as (operation id, encoded public key).
    rotation_requests: Vec<(String, String)>,
    /// The committed rotation; a replay must carry the same id and key.
    rotation_committed: Option<(String, String)>,
    /// Commit the rotation but drop the first response, modeling a lost reply.
    drop_rotation_response: bool,
    /// When set, `/keys` answers with this HTTP failure without committing.
    rotation_failure: Option<(u16, &'static str)>,
    /// The non-failure `/keys` state (default `"active"`).
    rotation_state: &'static str,
}

impl CloudFixture {
    fn handle(&mut self, request: MockRequest) -> MockResponse {
        let origin = format!("https://{}", request.headers["host"]);
        if request.path == "/api/v1/client/login" {
            self.session_number += 1;
            return MockResponse::json(
                200,
                &json!({
                    "verificationUri": format!("{origin}/device"),
                    "userCode": "FIXTURE",
                    "expiresAt": now_seconds() + 60,
                    "intervalSeconds": 1,
                }),
            );
        }
        assert!(request.headers.contains_key("authorization"));
        if self.account_disabled && request.path != "/api/v1/client/login" {
            return MockResponse::json(
                401,
                &json!({"code": "unauthenticated", "error": "unauthenticated"}),
            );
        }
        let active = || {
            json!({
                "state": "active",
                "sessionId": format!("fixture-session-{}", self.session_number),
                "expiresAt": now_seconds() + 3600,
                "account": {"id":"account","email":"","issuer":format!("{origin}/oidc"),"subject":"subject"},
                "workspace": {"id":"workspace"},
            })
        };
        match request.path.as_str() {
            "/api/v1/client/login/poll" | "/api/v1/client/me" => MockResponse::json(200, &active()),
            path if path.starts_with("/api/v1/client/hosts?") || path == "/api/v1/client/hosts" => {
                let route = self.advertise_host_route.then(|| {
                    json!({
                        "nodeId": "node-fixture",
                        "routeGeneration": 7,
                        "state": "open",
                        "directory": "fresh",
                        "httpsUrl": self.access_origin.as_str(),
                        "wsUrl": "",
                    })
                });
                MockResponse::json(
                    200,
                    &json!({
                        "workspace": {"id":"workspace"},
                        "hosts": [{
                            "hostId":"host-1","displayName":"Fixture","enrolled":true,"online":true,
                            "route": route,
                        }],
                    }),
                )
            }
            "/api/v1/client/session/permission/challenge" => MockResponse::json(
                200,
                &json!({
                    "challengeId": "fixture-challenge",
                    "nonce": URL_SAFE_NO_PAD.encode([61; 32]),
                    "expiresAt": now_seconds() + 60,
                }),
            ),
            "/api/v1/client/session/permission" => {
                self.revision += 1;
                MockResponse::json(
                    200,
                    &json!({
                        "region":"fixture-region",
                        "accessOrigin": self.access_origin,
                        "expiresAt": now_seconds() + 5,
                        "revision": self.revision,
                        "permit": format!("fixture-permit-{}", self.revision),
                    }),
                )
            }
            "/api/v1/client/hosts/host-2/pairing" if self.host_unavailable => {
                MockResponse::empty(503)
            }
            "/api/v1/client/hosts/host-1/pairing" | "/api/v1/client/hosts/host-2/pairing" => {
                if self.pairing_unavailable {
                    return MockResponse::empty(503);
                }
                let host = request.path.split('/').nth(5).unwrap();
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                if self.replay_conflict_operation.as_deref() == body["operationId"].as_str() {
                    return MockResponse::json(409, &json!({"code": "intent_conflict"}));
                }
                if self.pairing_device_revoked {
                    return MockResponse::json(403, &json!({"code": "device_revoked"}));
                }
                let key = URL_SAFE_NO_PAD
                    .decode(body["deviceIdentityKey"].as_str().unwrap())
                    .unwrap();
                let scope = ExternalAuthorization {
                    auth_version: "whalerein/v1/ext-auth-v1".into(),
                    purpose: "device_pairing".into(),
                    issuer: format!("{origin}/"),
                    audience: self.access_origin.to_string(),
                    workspace_id: "workspace".into(),
                    region_id: "fixture-region".into(),
                    host_id: host.into(),
                    device_id: body["deviceId"].as_str().unwrap().into(),
                    operation_id: body["operationId"].as_str().unwrap().into(),
                    enrollment_revision: "1".into(),
                    host_public_keys: vec![
                        self.host_key[..32].to_vec(),
                        self.host_key[32..].to_vec(),
                    ],
                    device_public_keys: vec![key],
                    ..Default::default()
                };
                MockResponse::json(
                    200,
                    &json!({
                        "operationId": scope.operation_id,
                        "authorization": scope,
                        "route": {"region": "fixture-region", "accessOrigin": self.access_origin},
                        "hostIdentityKey": URL_SAFE_NO_PAD.encode(&self.host_key),
                    }),
                )
            }
            path if path.starts_with("/api/v1/client/hosts/") && path.ends_with("/removal") => {
                if let Some(code) = self.removal_error {
                    MockResponse::json(
                        409,
                        &json!({"code": code, "message": "Host removal was refused"}),
                    )
                } else {
                    MockResponse::json(
                        202,
                        &json!({"operationId": "fixture-removal", "state": "removing"}),
                    )
                }
            }
            "/api/v1/client/clients" => {
                let mut clients = Vec::new();
                if let Some(current) = self.reported_device_id.clone() {
                    clients.push(json!({
                        "clientId": current,
                        "keyGeneration": 1,
                        "state": "active",
                        "deviceName": "Current iPhone",
                        "platform": "ios",
                        "createdAt": "2026-12-20T00:00:00Z",
                        "lastSeenAt": "2026-12-23T00:00:00Z",
                    }));
                }
                clients.push(json!({
                    "clientId": "device-other",
                    "keyGeneration": 1,
                    "state": "active",
                    "deviceName": "Old Phone",
                    "platform": "android",
                    "createdAt": "2026-12-01T00:00:00Z",
                    "lastSeenAt": "2026-12-02T00:00:00Z",
                }));
                let active = clients
                    .iter()
                    .filter(|client| client["state"] == "active")
                    .count();
                MockResponse::json(
                    200,
                    &json!({"clients": clients, "limit": 5, "activeCount": active}),
                )
            }
            path if path.starts_with("/api/v1/client/clients/") && path.ends_with("/revoke") => {
                let client_id = path.split('/').nth(5).unwrap_or_default();
                self.client_revocation_requests.push(client_id.to_owned());
                // Cloud's generic client revocation ends every linked App
                // session; model that for this installation (or when no
                // current client is configured) so a logout that revokes its
                // own installation does not look session-only in tests, while
                // revoking another installation leaves this session alive.
                if self
                    .reported_device_id
                    .as_deref()
                    .is_none_or(|current| current == client_id)
                {
                    self.revoked_session_number = Some(self.session_number);
                }
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                MockResponse::json(
                    200,
                    &json!({
                        "operationId": body["operationId"].as_str().unwrap_or_default(),
                        "state": "revoked",
                    }),
                )
            }
            path if path.starts_with("/api/v1/client/clients/") && path.ends_with("/keys") => {
                let client_id = path.split('/').nth(5).unwrap_or_default();
                let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
                let operation = body["operationId"].as_str().unwrap_or_default().to_owned();
                let key = body["deviceIdentityKey"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                self.rotation_requests
                    .push((operation.clone(), key.clone()));
                if let Some((status, code)) = self.rotation_failure {
                    return MockResponse::json(status, &json!({"code": code}));
                }
                if self.rotation_state != "active" {
                    return MockResponse::json(
                        200,
                        &json!({
                            "clientId": client_id,
                            "keyGeneration": 2,
                            "state": self.rotation_state,
                        }),
                    );
                }
                if let Some((committed_operation, committed_key)) = &self.rotation_committed {
                    if committed_operation != &operation || committed_key != &key {
                        // The old session can no longer rotate the installation
                        // to a different key after the first commit.
                        return MockResponse::json(401, &json!({"code": "unauthenticated"}));
                    }
                } else {
                    self.rotation_committed = Some((operation.clone(), key.clone()));
                    if self.drop_rotation_response {
                        return MockResponse::empty(503);
                    }
                }
                MockResponse::json(
                    200,
                    &json!({
                        "clientId": client_id,
                        "keyGeneration": 2,
                        "state": "active",
                    }),
                )
            }
            path if path.starts_with("/api/v1/client/hosts/host-2/devices/")
                && path.ends_with("/revoke") =>
            {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let requested = body["operationId"].as_str().unwrap().to_owned();
                self.revocation_requests.push(requested.clone());
                let operation = self.revocation_operation.clone().unwrap_or(requested);
                MockResponse::json(200, &json!({"operationId": operation, "state":"revoked"}))
            }
            "/api/v1/client/sessions" => MockResponse::json(
                200,
                &json!({
                    "sessions":[{"sessionId":"remote-fixture-session","instanceId":"remote-fixture-instance","expiresAt":now_seconds()+60,"state":"active"}]
                }),
            ),
            "/api/v1/client/sessions/remote-fixture-session/revoke" => {
                MockResponse::json(202, &json!({"state":"pending"}))
            }
            path if path.starts_with("/api/v1/client/sessions/") && path.ends_with("/revoke") => {
                self.logout_requests += 1;
                let session = path.split('/').nth(5).unwrap_or_default();
                if self
                    .revoked_session_number
                    .is_some_and(|number| session == format!("fixture-session-{number}"))
                {
                    return MockResponse::empty(401);
                }
                if self.logout_requests == 1 {
                    return MockResponse::json(202, &json!({"state":"pending"}));
                }
                MockResponse::json(200, &json!({"state":"revoked"}))
            }
            "/api/v1/client/session-revocations" => {
                MockResponse::json(200, &json!({"state":"revoked"}))
            }
            _ => MockResponse::empty(404),
        }
    }
}

fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn cloud_session_connect_recovers_original_pairing_after_logout_and_route_change() {
    let mut host = FakeHost::new();
    host.extra_host = true;
    let regional = Arc::new(Mutex::new(RegionalFixture {
        host,
        drop_finish_reply: true,
        outcome: "pending",
        ready_grant_id: "grant-1".into(),
        original_operation: None,
        failed_hello: None,
    }));
    let host_key = regional.lock().unwrap().host.identity.public_key().to_vec();
    let first_region = regional.clone();
    // Access can truncate the Host directory; script that explicitly so
    // recovery must not treat a partial listing as proof of absence.
    let hosts_truncated = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let header_flag = hosts_truncated.clone();
    let (access, access_ca) = MockServer::start_tls_with_headers(
        Arc::new(move |request| first_region.lock().unwrap().handle(request)),
        Arc::new(move |request| {
            if header_flag.load(std::sync::atomic::Ordering::Relaxed)
                && request.method == "GET"
                && (request.path == "/v1/hosts" || request.path.starts_with("/v1/hosts?"))
            {
                vec![("X-Whalerein-Hosts-Truncated".to_owned(), "true".to_owned())]
            } else {
                Vec::new()
            }
        }),
    )
    .await;
    let second_region = regional.clone();
    let (standby, standby_ca) = MockServer::start_tls(Arc::new(move |request| {
        second_region.lock().unwrap().handle(request)
    }))
    .await;
    let cloud = Arc::new(Mutex::new(CloudFixture {
        access_origin: access.url(),
        host_key,
        session_number: 0,
        revision: 0,
        logout_requests: 0,
        host_unavailable: true,
        revocation_operation: None,
        revocation_requests: Vec::new(),
        client_revocation_requests: Vec::new(),
        revoked_session_number: None,
        pairing_unavailable: false,
        replay_conflict_operation: None,
        pairing_device_revoked: false,
        account_disabled: false,
        removal_error: None,
        reported_device_id: None,
        advertise_host_route: false,
        rotation_requests: Vec::new(),
        rotation_committed: None,
        drop_rotation_response: false,
        rotation_failure: None,
        rotation_state: "active",
    }));
    let handler = cloud.clone();
    let (account, mut cloud_ca) = MockServer::start_tls(Arc::new(move |request| {
        handler.lock().unwrap().handle(request)
    }))
    .await;
    cloud_ca.extend(access_ca);
    cloud_ca.extend(standby_ca);

    let directory = tempfile::tempdir().unwrap();
    let initial_container = directory.path().join("initial-container");
    std::fs::create_dir(&initial_container).unwrap();
    let path = initial_container.join("cloud.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
    )
    .unwrap();
    let backend = Arc::new(crate::api::MemorySecretStore::new());
    let mut initial_instance = Instance::open(&path).unwrap();
    let definition = &mut initial_instance.cloud.as_mut().unwrap().definition;
    definition.api_origin = Some(account.url().to_string());
    definition.issuer = Some(account.url().join("oidc").unwrap().to_string());
    initial_instance.ca_pem = Some(cloud_ca);
    let open = |instance: Instance| {
        let instance = Arc::new(instance);
        let secrets = Arc::new(InstanceSecrets {
            backend: backend.clone(),
            instance: instance.clone(),
        });
        Core::from_parts(
            CoreOptions {
                data_dir: instance.runtime_dir(),
                secrets,
            },
            None,
            Some(instance),
            Arc::default(),
            None,
        )
    };
    let core = open(initial_instance.clone());

    assert!(matches!(
        core.status().await.unwrap().device_access,
        DeviceAccess::SignInRequired
    ));
    core.login(|prompt| assert_eq!(prompt.user_code, "FIXTURE"))
        .await
        .unwrap();
    assert_eq!(core.account_hosts().await.unwrap()[0].host_id, "host-1");
    let other_session = core.cloud_account_sessions().await.unwrap().remove(0);
    assert_eq!(
        core.revoke_cloud_account_session(&other_session.session_id)
            .await
            .unwrap(),
        crate::api::AccountSessionState::Pending
    );
    assert!(matches!(
        core.connect_cloud("missing").await,
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        core.connect_cloud("host-2").await,
        Err(CoreError::Unavailable(_))
    ));
    let pending_before_move = core.pending_cloud_pairings().unwrap();
    regional.lock().unwrap().failed_hello = Some((pending_before_move[0].0.clone(), 503));
    cloud.lock().unwrap().host_unavailable = false;
    assert!(matches!(
        core.connect_cloud("host-2").await,
        Err(CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::Unavailable),
            ..
        })
    ));
    cloud.lock().unwrap().host_unavailable = true;
    let session_before_move = core.cloud_session_id().unwrap();
    let device_before_move = core.device_identity().unwrap().device_id.clone();
    drop(core);
    let moved_container = directory.path().join("moved-container");
    std::fs::rename(&initial_container, &moved_container).unwrap();
    let mut moved_instance = initial_instance;
    moved_instance.config_path = moved_container.join("cloud.toml");
    moved_instance.root = moved_container.join("instance");
    let core = open(moved_instance);
    // A build without recovery may already have created an unpaired identity
    // in the new container while the account still names the original device.
    assert_ne!(
        core.device_identity().unwrap().device_id,
        device_before_move
    );
    assert!(!core.logout().await.unwrap());
    core.login(|_| {}).await.unwrap();
    assert_ne!(core.cloud_session_id().unwrap(), session_before_move);
    assert!(matches!(
        core.connect_cloud("host-2").await,
        Err(CoreError::Unavailable(_))
    ));
    let pending_after_move = core.pending_cloud_pairings().unwrap();
    assert_eq!(pending_after_move.len(), 1);
    assert_ne!(pending_after_move[0].0, pending_before_move[0].0);
    assert_eq!(
        core.device_identity().unwrap().device_id,
        device_before_move
    );
    assert!(core.connect_cloud("host-1").await.is_err());
    let pending = core.pending_cloud_pairings().unwrap();
    assert_eq!(pending.len(), 2);
    let (partial, _) = &pending[0];
    assert_eq!(
        regional.lock().unwrap().original_operation.as_ref(),
        Some(partial)
    );
    let session = core.cloud_session_id().unwrap().unwrap();

    core.logout().await.unwrap();
    assert!(core.account_status().unwrap().is_none());
    core.login(|_| {}).await.unwrap();
    assert_ne!(core.cloud_session_id().unwrap().as_ref(), Some(&session));
    regional.lock().unwrap().outcome = "missing";
    assert!(matches!(
        core.recover_cloud_pairing(partial).await,
        Err(CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::NotFound),
            ..
        })
    ));
    assert_eq!(core.pending_cloud_pairings().unwrap(), pending);
    regional.lock().unwrap().outcome = "pending";
    assert!(matches!(
        core.recover_cloud_pairing(partial).await,
        Err(CoreError::Conflict(_))
    ));
    cloud.lock().unwrap().access_origin = standby.url();
    assert!(matches!(
        core.recover_cloud_pairing(partial).await,
        Err(CoreError::Conflict(_))
    ));
    cloud.lock().unwrap().access_origin = access.url();
    {
        let mut region = regional.lock().unwrap();
        region.outcome = "ready";
        region.host.hide_primary_from_hosts = true;
    }
    // A truncated listing may simply omit the recovered Host past Access's
    // page limit. That is not proof the recovered grant is gone, so recovery
    // stays retryable and the pending pairing is preserved instead of mapping
    // a legitimate receipt to a security failure (and later `Revoked`).
    hosts_truncated.store(true, std::sync::atomic::Ordering::Relaxed);
    let truncated = core.recover_cloud_pairing(partial).await.unwrap_err();
    assert!(
        matches!(&truncated, CoreError::Unavailable(message) if message.contains("incomplete")),
        "a truncated Host grant listing must stay retryable: {truncated:?}"
    );
    assert_eq!(core.pending_cloud_pairings().unwrap(), pending);
    hosts_truncated.store(false, std::sync::atomic::Ordering::Relaxed);
    // Once the listing is complete and does not name the Host, the recovered
    // receipt is a proven security mismatch.
    assert!(matches!(
        core.recover_cloud_pairing(partial).await,
        Err(CoreError::Security(_))
    ));
    regional.lock().unwrap().host.hide_primary_from_hosts = false;
    // A ready outcome without the Host grant identity cannot establish a
    // channel; it must fail rather than commit an unusable profile.
    regional.lock().unwrap().ready_grant_id.clear();
    assert!(matches!(
        core.recover_cloud_pairing(partial).await,
        Err(CoreError::Conflict(_))
    ));
    assert_eq!(core.pending_cloud_pairings().unwrap(), pending);
    regional.lock().unwrap().ready_grant_id = "grant-1".into();
    // A Host that is present in the returned page is proven even when Access
    // truncated the same listing, so recovery must commit instead of staying
    // retryable.
    hosts_truncated.store(true, std::sync::atomic::Ordering::Relaxed);
    let recovered = core.recover_cloud_pairing(partial).await.unwrap();
    hosts_truncated.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(recovered.operation_id.as_ref(), Some(partial));
    assert_eq!(recovered.host_grant_id.as_deref(), Some("grant-1"));
    assert_eq!(
        core.current_config()
            .unwrap()
            .host_grant_id_for(&recovered.host_id),
        Some("grant-1")
    );
    // The recovered grant is not only recorded: the Host accepts a fresh
    // channel handshake carrying it.
    core.ensure_channel(&recovered.host_id, true).await.unwrap();
    assert_eq!(regional.lock().unwrap().host.last_hello_grant_id, "grant-1");
    assert_eq!(
        core.recover_cloud_pairing(partial).await.unwrap().device_id,
        recovered.device_id
    );
    assert_eq!(
        core.pending_cloud_pairings().unwrap(),
        vec![pending[1].clone()]
    );
    assert!(matches!(
        core.connect_cloud("host-2").await,
        Err(CoreError::Unavailable(_))
    ));
    assert_ne!(
        core.pending_cloud_pairings().unwrap(),
        vec![pending[1].clone()]
    );
    assert_eq!(
        core.connect_cloud("host-1").await.unwrap().operation_id,
        None
    );

    let retry = core.pending_cloud_pairings().unwrap().remove(0).0;
    {
        let mut region = regional.lock().unwrap();
        region.drop_finish_reply = false;
        region.failed_hello = Some((retry.clone(), 503));
    }
    cloud.lock().unwrap().host_unavailable = false;
    let active_session = core.cloud_session_id().unwrap();
    assert!(matches!(
        core.connect_cloud("host-2").await,
        Err(CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::Unavailable),
            ..
        })
    ));
    assert_eq!(
        core.pending_cloud_pairings().unwrap(),
        vec![(retry.clone(), "host-2".into())]
    );
    regional.lock().unwrap().failed_hello = Some((retry.clone(), 410));
    let second = core.connect_cloud("host-2").await.unwrap();
    assert_ne!(second.operation_id.as_ref().unwrap(), &retry);
    assert_eq!(core.cloud_session_id().unwrap(), active_session);
    assert_eq!(second.device_id, recovered.device_id);
    assert!(core.pending_cloud_pairings().unwrap().is_empty());
    // Another profile or operator already committed this Host/Device
    // revocation. Cloud returns that row's durable operation id; the accepted
    // revocation must settle locally instead of being treated as a scope
    // mismatch just because this profile's new operation id was not the first.
    cloud.lock().unwrap().revocation_operation = Some("other-actor-revocation".into());
    let revoked = core.revoke_cloud("host-2").await.unwrap();
    assert_eq!(revoked.operation_id, "other-actor-revocation");
    assert_eq!(revoked.state, cloud_pairing::CloudRevocationState::Revoked);
    core.set_default_host("host-1").unwrap();
    cloud.lock().unwrap().access_origin = standby.url();
    assert_eq!(core.hosts().await.unwrap()[0].host_id, "host-1");
    assert_eq!(
        core.access_address().as_deref(),
        Some(standby.url().as_str())
    );
    assert!(matches!(
        core.status().await.unwrap().device_access,
        DeviceAccess::Ready
    ));
    let mut watch = core
        .observe_session(
            &SessionKey::new("host-1", "session-1").unwrap(),
            crate::api::ObservationInterests::questions(),
            crate::api::Cancellation::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        core.revoke_all_cloud_account_sessions().await.unwrap(),
        crate::api::AccountSessionState::Revoked
    );
    let status = core.status().await.unwrap();
    assert!(matches!(status.device_access, DeviceAccess::SignInRequired));
    assert!(status.default_host.is_none());
    core.login(|_| {}).await.unwrap();
    let mut replacement = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match core
                .observe_session(
                    &SessionKey::new("host-1", "session-1").unwrap(),
                    crate::api::ObservationInterests::questions(),
                    crate::api::Cancellation::new(),
                )
                .await
            {
                Ok(replacement) => break replacement,
                Err(CoreError::Conflict(_)) => tokio::time::sleep(Duration::from_millis(20)).await,
                Err(error) => panic!("a current session could not attach an observation: {error}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(watch.next_event().await.is_none());
    assert!(matches!(
        watch.take_terminal_error(),
        Some(CoreError::AuthenticationRequired)
    ));
    replacement.close().await;
}

#[tokio::test]
async fn cloud_transport_deduplicates_concurrent_renewals_and_revalidates_soft_expiry_in_background(
) {
    let permission_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = permission_calls.clone();
    let (account, cloud_ca) =
        MockServer::start_tls(Arc::new(move |request| match request.path.as_str() {
            "/api/v1/client/login" => {
                let origin = format!("https://{}", request.headers["host"]);
                MockResponse::json(
                    200,
                    &json!({
                        "userCode": "FIXTURE",
                        "verificationUri": format!("{origin}/device"),
                        "expiresAt": now_seconds() + 60,
                        "intervalSeconds": 1,
                    }),
                )
            }
            "/api/v1/client/login/poll" | "/api/v1/client/me" => {
                let origin = format!("https://{}", request.headers["host"]);
                MockResponse::json(
                    200,
                    &json!({
                        "state": "active",
                        "sessionId": "sf-session",
                        "expiresAt": now_seconds() + 3600,
                        "account": {"id": "acc", "email": "sf@example.test", "issuer": format!("{origin}/oidc"), "subject": "subject"},
                        "workspace": {"id": "ws", "name": "Workspace"},
                    }),
                )
            }
            "/api/v1/client/session/permission/challenge" => MockResponse::json(
                200,
                &json!({
                    "challengeId": "sf-challenge",
                    "nonce": URL_SAFE_NO_PAD.encode([77; 32]),
                    "expiresAt": now_seconds() + 60,
                }),
            ),
            "/api/v1/client/session/permission" => {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                std::thread::sleep(Duration::from_millis(50));
                MockResponse::json(
                    200,
                    &json!({
                        "region": "fixture-region",
                        "accessOrigin": "https://access.fixture.test",
                        "expiresAt": now_seconds() + 60,
                        "revision": n,
                        "permit": format!("fixture-permit-{n}"),
                    }),
                )
            }
            _ => MockResponse::empty(404),
        }))
        .await;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cloud.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
    )
    .unwrap();
    let backend = Arc::new(crate::api::MemorySecretStore::new());
    let mut instance = Instance::open(&path).unwrap();
    let definition = &mut instance.cloud.as_mut().unwrap().definition;
    definition.api_origin = Some(account.url().to_string());
    definition.issuer = Some(account.url().join("oidc").unwrap().to_string());
    instance.ca_pem = Some(cloud_ca);
    let instance = Arc::new(instance);
    let secrets = Arc::new(InstanceSecrets {
        backend: backend.clone(),
        instance: instance.clone(),
    });
    let core = Core::from_parts(
        CoreOptions {
            data_dir: instance.runtime_dir(),
            secrets: secrets.clone(),
        },
        None,
        Some(instance),
        Arc::default(),
        None,
    );
    core.login(|_| {}).await.unwrap();

    // 6 concurrent callers with no cached permit must single-flight into 1 server call.
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let c = core.clone();
        tasks.push(tokio::spawn(async move { c.cloud_transport().await }));
    }
    for task in tasks {
        let region = task.await.unwrap().unwrap().unwrap();
        assert_eq!(region.permission().unwrap().revision, 1);
    }
    assert_eq!(
        permission_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // Subsequent call hits the fresh cache without touching the server.
    let cached = core.cloud_transport().await.unwrap().unwrap();
    assert_eq!(cached.permission().unwrap().revision, 1);
    assert_eq!(
        permission_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // Move into the soft-expiry window (renew_after passed, > 5s still remaining):
    // foreground returns the cached revision immediately and triggers 1 background renewal.
    let raw = secrets.load("cloud-app-session").unwrap().unwrap();
    let mut state: Value = serde_json::from_slice(&raw).unwrap();
    state["active"]["regional"]["permissions"]["https://access.fixture.test"]["renewAfter"] =
        json!(now_seconds() - 1);
    secrets
        .save("cloud-app-session", &serde_json::to_vec(&state).unwrap())
        .unwrap();

    let fast = core.cloud_transport().await.unwrap().unwrap();
    assert_eq!(fast.permission().unwrap().revision, 1);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if permission_calls.load(std::sync::atomic::Ordering::SeqCst) == 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background renewal did not run"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn cloud_core_for_revocation_test() -> (
    Core,
    Arc<Mutex<CloudFixture>>,
    Arc<Mutex<RegionalFixture>>,
    MockServer,
    MockServer,
    tempfile::TempDir,
) {
    let mut host = FakeHost::new();
    host.extra_host = true;
    let regional = Arc::new(Mutex::new(RegionalFixture {
        host,
        drop_finish_reply: false,
        outcome: "ready",
        ready_grant_id: "grant-1".into(),
        original_operation: None,
        failed_hello: None,
    }));
    let host_key = regional.lock().unwrap().host.identity.public_key().to_vec();
    let region = regional.clone();
    let (access, access_ca) = MockServer::start_tls(Arc::new(move |request| {
        region.lock().unwrap().handle(request)
    }))
    .await;
    let cloud = Arc::new(Mutex::new(CloudFixture {
        access_origin: access.url(),
        host_key,
        session_number: 0,
        revision: 0,
        logout_requests: 0,
        host_unavailable: false,
        revocation_operation: None,
        revocation_requests: Vec::new(),
        client_revocation_requests: Vec::new(),
        revoked_session_number: None,
        pairing_unavailable: false,
        replay_conflict_operation: None,
        pairing_device_revoked: false,
        account_disabled: false,
        removal_error: None,
        reported_device_id: None,
        advertise_host_route: false,
        rotation_requests: Vec::new(),
        rotation_committed: None,
        drop_rotation_response: false,
        rotation_failure: None,
        rotation_state: "active",
    }));
    let handler = cloud.clone();
    let (account, mut cloud_ca) = MockServer::start_tls(Arc::new(move |request| {
        handler.lock().unwrap().handle(request)
    }))
    .await;
    cloud_ca.extend(access_ca);

    let directory = tempfile::tempdir().unwrap();
    let container = directory.path().join("container");
    std::fs::create_dir(&container).unwrap();
    let path = container.join("cloud.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
    )
    .unwrap();
    let backend = Arc::new(crate::api::MemorySecretStore::new());
    let mut instance = Instance::open(&path).unwrap();
    let definition = &mut instance.cloud.as_mut().unwrap().definition;
    definition.api_origin = Some(account.url().to_string());
    definition.issuer = Some(account.url().join("oidc").unwrap().to_string());
    instance.ca_pem = Some(cloud_ca);
    let instance = Arc::new(instance);
    let secrets = Arc::new(InstanceSecrets {
        backend,
        instance: instance.clone(),
    });
    let core = Core::from_parts(
        CoreOptions {
            data_dir: instance.runtime_dir(),
            secrets,
        },
        None,
        Some(instance),
        Arc::default(),
        None,
    );
    core.login(|_| {}).await.unwrap();
    let paired = core.connect_cloud("host-2").await.expect("initial pairing");
    assert_eq!(paired.host_id, "host-2");
    (core, cloud, regional, access, account, directory)
}

#[tokio::test]
async fn cloud_revocation_rejects_an_empty_operation_id() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    // A malformed response with no operation identity must not be accepted as
    // a revocation or persisted as one.
    cloud.lock().unwrap().revocation_operation = Some(String::new());
    let rejected = core.revoke_cloud("host-2").await.unwrap_err();
    assert!(
        matches!(
            rejected,
            CoreError::Security(ref message)
                if message == "Cloud revocation operation identity is missing"
        ),
        "{rejected:?}"
    );
    let requests = cloud.lock().unwrap().revocation_requests.clone();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].is_empty());
    assert_ne!(
        core.local_cloud_revocation_state().unwrap(),
        Some("revoked")
    );
}

#[tokio::test]
async fn cloud_revocation_reuses_the_adopted_durable_id_on_retry() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    // Cloud already holds another actor's durable revocation id for this
    // Host/Device. The accepted id is adopted and reused on a later retry.
    cloud.lock().unwrap().revocation_operation = Some("durable-revocation".into());
    let first = core.revoke_cloud("host-2").await.expect("first revocation");
    assert_eq!(first.operation_id, "durable-revocation");
    assert_eq!(first.state, cloud_pairing::CloudRevocationState::Revoked);
    let requests = cloud.lock().unwrap().revocation_requests.clone();
    assert_eq!(requests.len(), 1);
    assert_ne!(requests[0], "durable-revocation");
    assert_eq!(
        core.local_cloud_revocation_state().unwrap(),
        Some("revoked")
    );

    let retry = core.revoke_cloud("host-2").await.expect("revocation retry");
    assert_eq!(retry.operation_id, "durable-revocation");
    let requests = cloud.lock().unwrap().revocation_requests.clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1], "durable-revocation",
        "a retry must reuse the adopted durable operation id"
    );
}

/// A client-key rotation revokes every Host grant. The local profile keeps its
/// old Host pin and cached pairing material, so re-pairing that same Host must
/// not treat the authoritative absence of a reusable grant as a fatal error.
#[tokio::test]
async fn rotated_client_can_re_pair_its_hosts_after_rotation() {
    let regional = Arc::new(Mutex::new(RegionalFixture {
        host: FakeHost::new(),
        drop_finish_reply: false,
        outcome: "ready",
        ready_grant_id: "grant-1".into(),
        original_operation: None,
        failed_hello: None,
    }));
    let host_key = regional.lock().unwrap().host.identity.public_key().to_vec();
    let first_region = regional.clone();
    // Access can truncate the Host directory; script that explicitly so the
    // re-pair path must not treat a partial grant listing as authoritative.
    let hosts_truncated = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let header_flag = hosts_truncated.clone();
    let (access, access_ca) = MockServer::start_tls_with_headers(
        Arc::new(move |request| first_region.lock().unwrap().handle(request)),
        Arc::new(move |request| {
            if header_flag.load(std::sync::atomic::Ordering::Relaxed)
                && request.method == "GET"
                && (request.path == "/v1/hosts" || request.path.starts_with("/v1/hosts?"))
            {
                vec![("X-Whalerein-Hosts-Truncated".to_owned(), "true".to_owned())]
            } else {
                Vec::new()
            }
        }),
    )
    .await;
    let cloud = Arc::new(Mutex::new(CloudFixture {
        access_origin: access.url(),
        host_key,
        session_number: 0,
        revision: 0,
        logout_requests: 0,
        host_unavailable: false,
        revocation_operation: None,
        revocation_requests: Vec::new(),
        client_revocation_requests: Vec::new(),
        revoked_session_number: None,
        pairing_unavailable: false,
        replay_conflict_operation: None,
        pairing_device_revoked: false,
        account_disabled: false,
        removal_error: None,
        reported_device_id: None,
        advertise_host_route: false,
        rotation_requests: Vec::new(),
        rotation_committed: None,
        drop_rotation_response: false,
        rotation_failure: None,
        rotation_state: "active",
    }));
    let handler = cloud.clone();
    let (account, mut cloud_ca) = MockServer::start_tls(Arc::new(move |request| {
        handler.lock().unwrap().handle(request)
    }))
    .await;
    cloud_ca.extend(access_ca);

    let directory = tempfile::tempdir().unwrap();
    let container = directory.path().join("container");
    std::fs::create_dir(&container).unwrap();
    let path = container.join("cloud.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
    )
    .unwrap();
    let backend = Arc::new(crate::api::MemorySecretStore::new());
    let mut instance = Instance::open(&path).unwrap();
    let definition = &mut instance.cloud.as_mut().unwrap().definition;
    definition.api_origin = Some(account.url().to_string());
    definition.issuer = Some(account.url().join("oidc").unwrap().to_string());
    instance.ca_pem = Some(cloud_ca);
    let instance = Arc::new(instance);
    let secrets = Arc::new(InstanceSecrets {
        backend: backend.clone(),
        instance: instance.clone(),
    });
    let core = Core::from_parts(
        CoreOptions {
            data_dir: instance.runtime_dir(),
            secrets,
        },
        None,
        Some(instance),
        Arc::default(),
        None,
    );

    core.login(|_| {}).await.unwrap();
    let initial = core.connect_cloud("host-1").await.expect("initial pairing");
    assert!(initial.operation_id.is_some());
    assert_eq!(initial.host_grant_id.as_deref(), Some("grant-1"));
    assert!(core.is_paired());
    let finishes_before = regional.lock().unwrap().host.pair_finish_calls;
    assert!(finishes_before >= 1, "the initial pairing must finish once");

    // The Cloud rotation revokes every Host grant. Access therefore no longer
    // lists the revoked Host as a reusable grant for this Device.
    core.rotate_device().await.expect("client rotation");
    // A truncated listing that still names the Host already proves the pinned
    // grant is reusable; truncation must not force a fresh pairing.
    hosts_truncated.store(true, std::sync::atomic::Ordering::Relaxed);
    let reused = core
        .connect_cloud("host-1")
        .await
        .expect("a truncated listing that names the Host proves the grant reusable");
    hosts_truncated.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        reused.operation_id.is_none(),
        "a reusable listed grant needs no fresh pairing"
    );
    assert_eq!(reused.host_grant_id.as_deref(), Some("grant-1"));
    assert_eq!(
        regional.lock().unwrap().host.pair_finish_calls,
        finishes_before,
        "reusing the listed grant must not finish a new pairing"
    );
    regional.lock().unwrap().host.hide_primary_from_hosts = true;
    {
        // A fresh Host-owned grant identity distinguishes the re-paired grant
        // from the revoked one in both the FINISH reply and the ready status.
        let mut fixture = regional.lock().unwrap();
        fixture.ready_grant_id = "grant-2".into();
        fixture.host.pair_grant_id = "grant-2".into();
    }

    // A truncated listing can hide a still-valid grant. Re-pairing must not
    // begin while the listing is incomplete; the caller gets a retryable
    // error and no fresh pairing is admitted.
    hosts_truncated.store(true, std::sync::atomic::Ordering::Relaxed);
    let truncated = core.connect_cloud("host-1").await.unwrap_err();
    assert!(
        matches!(&truncated, CoreError::Unavailable(message) if message.contains("incomplete")),
        "a truncated Host grant listing must stay retryable: {truncated:?}"
    );
    assert_eq!(
        regional.lock().unwrap().host.pair_finish_calls,
        finishes_before,
        "an incomplete listing must not start a fresh pairing"
    );
    assert!(
        core.pending_cloud_pairings().unwrap().is_empty(),
        "an incomplete listing must not admit a replacement pairing"
    );
    hosts_truncated.store(false, std::sync::atomic::Ordering::Relaxed);

    let repaired = core
        .connect_cloud("host-1")
        .await
        .expect("a rotated client must be able to re-pair its ineligible Host");
    assert!(
        repaired.operation_id.is_some(),
        "re-pairing must run a fresh pairing, not reuse the revoked grant"
    );
    assert_eq!(repaired.host_id, "host-1");
    assert_eq!(repaired.host_grant_id.as_deref(), Some("grant-2"));
    assert_eq!(
        core.current_config().unwrap().host_grant_id_for("host-1"),
        Some("grant-2"),
        "the fresh grant identity must be persisted locally"
    );
    assert_eq!(
        regional.lock().unwrap().host.pair_finish_calls,
        finishes_before + 1,
        "re-pairing must finish a new pairing, not replay the old one"
    );
    core.ensure_channel("host-1", true)
        .await
        .expect("the re-paired grant must open an authenticated channel");
}

/// A client-key rotation commits atomically on Cloud, but its response can be
/// lost. Retrying `device rotate` must replay the persisted operation and new
/// key; minting a fresh operation against the already-rotated installation is
/// rejected and would strand the profile on its old key.
#[tokio::test]
async fn client_rotation_recovers_a_lost_response_with_the_original_operation() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let before = core.device_identity().unwrap().key.public_key().to_vec();
    cloud.lock().unwrap().drop_rotation_response = true;

    let error = core.rotate_device().await.unwrap_err();
    assert!(matches!(error, CoreError::Unavailable(_)), "{error:?}");
    assert_eq!(
        core.device_identity().unwrap().key.public_key(),
        before.as_slice(),
        "a lost rotation response must not replace the local key before it is confirmed"
    );

    core.rotate_device()
        .await
        .expect("the saved operation and key are replayed");
    let after = core.device_identity().unwrap().key.public_key().to_vec();
    assert_ne!(after, before);
    let requests = cloud.lock().unwrap().rotation_requests.clone();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0], requests[1],
        "a retry must reuse the exact operation id and new key"
    );
}

/// A rotation rejection that can never converge must retire the persisted
/// operation/key so a later `device rotate` starts fresh instead of replaying
/// the rejected request forever. Transport/timeout and authentication failures
/// stay replayable (see the lost-response and auth tests).
#[tokio::test]
async fn terminal_rotation_outcomes_retire_the_pending_operation() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    struct Case {
        label: &'static str,
        failure: Option<(u16, &'static str)>,
        state: &'static str,
    }
    let cases = [
        Case {
            label: "not_found",
            failure: Some((404, "not_found")),
            state: "active",
        },
        Case {
            label: "revoked",
            failure: Some((403, "device_revoked")),
            state: "active",
        },
        Case {
            label: "upgrade_required",
            failure: Some((426, "client_upgrade_required")),
            state: "active",
        },
        Case {
            label: "authorization_expired",
            failure: Some((403, "authorization_expired")),
            state: "active",
        },
        Case {
            label: "non_active",
            failure: None,
            state: "failed",
        },
    ];
    for Case {
        label,
        failure,
        state,
    } in cases
    {
        let before = core.device_identity().unwrap().key.public_key().to_vec();
        {
            let mut fixture = cloud.lock().unwrap();
            fixture.rotation_requests.clear();
            fixture.rotation_committed = None;
            fixture.rotation_failure = failure;
            fixture.rotation_state = state;
        }
        let rejected = core
            .rotate_device()
            .await
            .expect_err("the terminal rotation outcome must be reported");
        match label {
            "not_found" => assert!(
                matches!(rejected, CoreError::NotFound(_)),
                "{label}: {rejected:?}"
            ),
            "revoked" => assert!(
                matches!(rejected, CoreError::Revoked),
                "{label}: {rejected:?}"
            ),
            "authorization_expired" => assert!(
                matches!(rejected, CoreError::AuthorizationExpired),
                "{label}: {rejected:?}"
            ),
            _ => assert!(
                matches!(rejected, CoreError::ProtocolIncompatible),
                "{label}: {rejected:?}"
            ),
        }
        {
            let mut fixture = cloud.lock().unwrap();
            fixture.rotation_failure = None;
            fixture.rotation_state = "active";
        }
        core.rotate_device().await.unwrap_or_else(|error| {
            panic!("{label}: a fresh rotation after a terminal rejection must work: {error:?}")
        });
        let requests = cloud.lock().unwrap().rotation_requests.clone();
        assert_eq!(requests.len(), 2, "{label}: rotation requests");
        assert!(
            requests[0] != requests[1],
            "{label}: a terminal outcome must retire the operation/key instead of replaying it"
        );
        assert_ne!(
            core.device_identity().unwrap().key.public_key(),
            before.as_slice(),
            "{label}: the fresh rotation must replace the local key"
        );
    }
}

/// Authentication failures are replayable: after re-authentication the saved
/// operation/key can still converge, so it must not be discarded.
#[tokio::test]
async fn an_authentication_failure_keeps_the_pending_rotation_for_replay() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let before = core.device_identity().unwrap().key.public_key().to_vec();
    cloud.lock().unwrap().rotation_failure = Some((401, "unauthenticated"));

    let rejected = core
        .rotate_device()
        .await
        .expect_err("the authentication failure must be reported");
    assert!(matches!(rejected, CoreError::Unauthorized), "{rejected:?}");

    cloud.lock().unwrap().rotation_failure = None;
    core.rotate_device()
        .await
        .expect("the saved operation/key is replayed after re-authentication");
    let requests = cloud.lock().unwrap().rotation_requests.clone();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0] == requests[1],
        "an authentication failure must keep the saved operation/key for replay"
    );
    assert_ne!(
        core.device_identity().unwrap().key.public_key(),
        before.as_slice()
    );
}

/// Signing out ends the Cloud App session only. Cloud's installation-revoke
/// route also ends every linked session and revokes every Host grant, so
/// calling it on sign-out would silently destroy the installation and local
/// drafts that the documented sign-out contract keeps for a later login.
#[tokio::test]
async fn cloud_sign_out_keeps_the_paired_installation_and_local_drafts() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let device_id = core.device_identity().unwrap().device_id.clone();
    core.save_draft("host-2", "session-1", "unsent draft")
        .unwrap();

    let complete = core.logout().await.expect("sign out");
    assert!(
        !complete,
        "the fixture's first session revocation is pending, not confirmed"
    );
    assert!(
        core.account_logout_pending().unwrap(),
        "the pending remote sign-out is durable and retried later"
    );

    assert!(
        core.account_status().unwrap().is_none(),
        "sign-out must end the local account session"
    );
    let installation_revocations = cloud.lock().unwrap().client_revocation_requests.clone();
    assert!(
        installation_revocations.is_empty(),
        "sign-out must end the App session, not revoke the installation: {installation_revocations:?}"
    );
    assert!(
        core.is_paired(),
        "sign-out must keep Host pins so a later login can reuse the existing grants"
    );
    assert_eq!(
        core.device_identity().unwrap().device_id,
        device_id,
        "sign-out must keep the Noise identity"
    );
    assert_eq!(
        core.load_draft("host-2", "session-1").unwrap().as_deref(),
        Some("unsent draft"),
        "sign-out must keep local drafts"
    );
    assert!(
        cloud.lock().unwrap().logout_requests >= 1,
        "sign-out must still end the Cloud App session"
    );

    // A later attempt retries the durable pending session revocation to
    // completion without touching the installation or local profile.
    assert!(
        core.logout().await.expect("retry sign-out"),
        "the pending session revocation must retry to completion"
    );
    assert!(!core.account_logout_pending().unwrap());
    assert_eq!(cloud.lock().unwrap().logout_requests, 2);
    assert!(core.is_paired());
    assert_eq!(core.device_identity().unwrap().device_id, device_id);
    assert_eq!(
        core.load_draft("host-2", "session-1").unwrap().as_deref(),
        Some("unsent draft")
    );
}

/// Removing the current installation is an explicit device operation. Cloud
/// ends every App session linked to it, so the local signed-in state must not
/// survive the confirmed revocation.
#[tokio::test]
async fn revoking_the_current_client_ends_the_local_account_session() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let device_id = core.device_identity().unwrap().device_id.clone();

    let outcome = core
        .revoke_cloud_device(&device_id)
        .await
        .expect("revoke the current device");
    assert_eq!(outcome.state, cloud_pairing::CloudRevocationState::Revoked);
    assert_eq!(
        cloud.lock().unwrap().client_revocation_requests,
        vec![device_id],
        "the current installation must be the revoked client"
    );
    assert!(
        core.account_status().unwrap().is_none(),
        "Cloud ended the revoked installation's App sessions; local state must sign out"
    );
    assert_eq!(
        core.current_cloud_session_id().unwrap(),
        None,
        "no stale signed-in session identity may remain"
    );
    assert!(
        !core.is_paired(),
        "removing the installation retires its local Host pairing"
    );
}

/// A Cloud pairing authorization that replays with `409 intent_conflict` (the
/// Host's regional target moved after the operation was authorized) can never
/// complete. The retained route-saved operation must be discarded so the next
/// connect starts a fresh operation instead of replaying the refusal forever.
#[tokio::test]
async fn cloud_pairing_replay_after_target_migration_clears_the_stale_operation() {
    let (core, cloud, regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    // A pending operation with no authorized route yet.
    cloud.lock().unwrap().pairing_unavailable = true;
    let first = core.connect_cloud("host-1").await.unwrap_err();
    assert!(matches!(first, CoreError::Unavailable(_)), "{first:?}");
    let pending = core.pending_cloud_pairings().unwrap();
    assert_eq!(pending.len(), 1);
    let (stale, host) = pending[0].clone();
    assert_eq!(host, "host-1");

    // Authorization succeeds and Core persists the route before the regional
    // HELLO fails, leaving a route-saved pending operation.
    cloud.lock().unwrap().pairing_unavailable = false;
    regional.lock().unwrap().failed_hello = Some((stale.clone(), 503));
    let _uncertain = core.connect_cloud("host-1").await.unwrap_err();
    assert_eq!(
        core.pending_cloud_pairings().unwrap(),
        vec![(stale.clone(), "host-1".into())],
        "the route-saved operation is retained while its outcome is uncertain"
    );

    // Cloud now refuses the retained operation id because it binds the old
    // regional target.
    cloud.lock().unwrap().replay_conflict_operation = Some(stale.clone());
    let conflict = core.connect_cloud("host-1").await.unwrap_err();
    assert!(matches!(conflict, CoreError::Conflict(_)), "{conflict:?}");
    assert!(
        core.pending_cloud_pairings().unwrap().is_empty(),
        "a terminal pairing authorization conflict must invalidate the saved-route operation"
    );

    // Cloud keeps refusing the stale id; a fresh operation is accepted.
    let repaired = core
        .connect_cloud("host-1")
        .await
        .expect("a fresh pairing after target migration");
    assert_ne!(repaired.operation_id.as_deref(), Some(stale.as_str()));
    assert_eq!(repaired.host_id, "host-1");
    assert!(core.pending_cloud_pairings().unwrap().is_empty());
}

/// Disabling an account revokes every App session. A pending pairing that
/// never reached an authorized route cannot have created a grant, so a 401
/// before pairing must retire it instead of leaving the Host permanently
/// fenced behind an operation that can only replay the refusal.
#[tokio::test]
async fn an_account_disabled_before_pairing_authorization_retires_the_unrouted_pending_operation() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    // Only an unrouted pending operation exists: authorization never happened.
    cloud.lock().unwrap().pairing_unavailable = true;
    let first = core.connect_cloud("host-1").await.unwrap_err();
    assert!(matches!(first, CoreError::Unavailable(_)), "{first:?}");
    assert_eq!(core.pending_cloud_pairings().unwrap().len(), 1);

    {
        let mut fixture = cloud.lock().unwrap();
        fixture.pairing_unavailable = false;
        fixture.account_disabled = true;
    }
    let denied = core.connect_cloud("host-1").await.unwrap_err();
    assert!(
        matches!(
            denied,
            CoreError::AuthenticationRequired | CoreError::Unauthorized
        ),
        "{denied:?}"
    );
    assert!(
        core.pending_cloud_pairings().unwrap().is_empty(),
        "an authentication failure before authorization must retire the unrouted pending operation"
    );
    assert_eq!(core.current_cloud_session_id().unwrap(), None);
}

/// The same cleanup applies when the revoked session was already observed and
/// discarded (for example by a status refresh) before the next connect.
#[tokio::test]
async fn an_account_disabled_before_connect_retires_the_unrouted_pending_operation() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    cloud.lock().unwrap().pairing_unavailable = true;
    let first = core.connect_cloud("host-1").await.unwrap_err();
    assert!(matches!(first, CoreError::Unavailable(_)), "{first:?}");

    {
        let mut fixture = cloud.lock().unwrap();
        fixture.pairing_unavailable = false;
        fixture.account_disabled = true;
    }
    let status = core.status().await.expect("status");
    assert!(
        matches!(status.account_state, crate::api::AccountState::SignedOut),
        "the revoked session must be signed out: {:?}",
        status.account_state
    );

    let denied = core.connect_cloud("host-1").await.unwrap_err();
    assert!(
        matches!(
            denied,
            CoreError::AuthenticationRequired | CoreError::Unauthorized
        ),
        "{denied:?}"
    );
    assert!(
        core.pending_cloud_pairings().unwrap().is_empty(),
        "a pre-I/O authentication failure must retire the unrouted pending operation"
    );
}

/// Bulk sign-out is one of the few account operations that used a raw scoped
/// POST. A 401 there means Cloud already revoked the session or disabled the
/// account; the local session must be retired instead of replaying the same
/// refusal on every retry.
#[tokio::test]
async fn bulk_account_sign_out_after_account_disable_retires_the_local_session() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    cloud.lock().unwrap().account_disabled = true;

    let error = core.revoke_all_cloud_account_sessions().await.unwrap_err();
    assert!(
        matches!(
            error,
            CoreError::AuthenticationRequired | CoreError::Unauthorized
        ),
        "{error:?}"
    );
    assert_eq!(
        core.current_cloud_session_id().unwrap(),
        None,
        "the revoked App session must not remain locally active"
    );
}

/// Core follows the Host's advertised regional route before pairing. The CLI
/// calls `connect_cloud` directly instead of going through the app backend's
/// separate route refresh, so a stale persisted Access URL must not turn a
/// Cloud-authorized pairing into "Host is assigned to another regional
/// authority".
#[tokio::test]
async fn cloud_connect_follows_the_hosts_advertised_route_before_pairing() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let current = core
        .current_config()
        .expect("paired profile")
        .access_url
        .clone();
    // The Host is reachable through the current Access node while this
    // profile still pins the previous (migrated) route.
    let mut config = core.current_config().expect("paired profile");
    config.access_url = "https://stale-route.invalid/".into();
    config.ws_url = None;
    core.config_store().save(&config).unwrap();
    core.refresh_regional_state().unwrap();
    cloud.lock().unwrap().advertise_host_route = true;

    let paired = core
        .connect_cloud("host-1")
        .await
        .expect("the directory route is followed before pairing");

    assert_eq!(paired.host_id, "host-1");
    assert_eq!(
        core.current_config().expect("paired profile").access_url,
        current,
        "the persisted route must be updated to the Host's advertised Access node"
    );
}

/// A Host listed with an unverifiable regional target refuses native removal
/// with `409 target_verification_required` and persists no intent. Repeating
/// the request cannot verify the target, so Core must surface a terminal
/// conflict with a truthful remedy rather than a retryable outage.
#[tokio::test]
async fn remove_cloud_host_target_verification_failure_is_terminal() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    cloud.lock().unwrap().removal_error = Some("target_verification_required");
    let error = core.remove_cloud_host("host-2").await.unwrap_err();
    assert!(
        matches!(error, CoreError::RemovalReviewRequired(_)),
        "{error:?}"
    );
    assert_eq!(error.action(), "review_in_console");
    assert_eq!(error.exit_code(), 8);
    assert!(!error.is_retryable_transport());
    assert!(error.to_string().contains("verified enrollment"), "{error}");
    assert!(
        core.is_paired(),
        "a refused removal must not retire the local Host pairing"
    );
}

/// Cloud accepts a Host removal with `202 removing` and hides the Host from
/// the native directory while the row is still removing. The local pairing
/// for that Host is no longer usable, so Core must retire its pin, pending
/// pairing, default Host and last-session pointers while keeping the signed-in
/// account and device identity for pairing another Host.
#[tokio::test]
async fn removing_the_last_cloud_host_retires_local_pairing_but_keeps_the_account() {
    let (core, _cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let device_id = core.device_identity().unwrap().device_id.clone();
    core.set_default_host("host-2").unwrap();
    core.set_last_session(&crate::app_state::LastSessionRef {
        host_id: "host-2".into(),
        session_id: "session-1".into(),
        title: String::new(),
    })
    .unwrap();

    let state = core.remove_cloud_host("host-2").await.expect("remove");
    assert_eq!(state, "removing");
    assert!(!core.is_paired(), "the removed Host keeps no local pairing");
    assert!(core.current_config().is_none());
    assert_eq!(core.default_host().unwrap(), None);
    assert_eq!(core.last_session().unwrap(), None);
    assert!(
        core.account_status().unwrap().is_some(),
        "Host removal must keep the signed-in Cloud account"
    );
    assert_eq!(
        core.device_identity().unwrap().device_id,
        device_id,
        "Host removal must keep the installation identity for another Host"
    );

    let repeated = core
        .remove_cloud_host("host-2")
        .await
        .expect("a repeated removal is idempotent");
    assert_eq!(repeated, "removing");
    assert!(!core.is_paired());
}

#[tokio::test]
async fn removing_a_cloud_host_retires_its_unrouted_pending_pairing() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let paired = core.current_config().expect("paired profile");
    cloud.lock().unwrap().pairing_unavailable = true;
    let first = core.connect_cloud("host-1").await.unwrap_err();
    assert!(matches!(first, CoreError::Unavailable(_)), "{first:?}");
    assert_eq!(core.pending_cloud_pairings().unwrap().len(), 1);
    cloud.lock().unwrap().pairing_unavailable = false;

    core.remove_cloud_host("host-1").await.expect("remove");
    assert!(
        core.pending_cloud_pairings().unwrap().is_empty(),
        "a removed Host must not keep a pending pairing to replay"
    );
    assert_eq!(core.current_config(), Some(paired));
}

#[tokio::test]
async fn removing_a_primary_cloud_host_promotes_a_sibling_pairing() {
    let (core, _cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let mut config = core.current_config().expect("paired profile");
    let pin = config.host_fingerprint.clone().expect("primary pin");
    let grant = config
        .host_grant_id_for("host-2")
        .expect("primary grant")
        .to_owned();
    config
        .host_fingerprints
        .insert("host-1".into(), pin.clone());
    config.set_host_grant_id("host-1", &grant);
    core.config_store().save(&config).unwrap();
    *core.config.write().unwrap() = Some(config);
    core.set_default_host("host-2").unwrap();

    core.remove_cloud_host("host-2").await.expect("remove");
    let config = core.current_config().expect("sibling pairing remains");
    assert_eq!(config.host_id, "host-1");
    assert_eq!(config.host_fingerprint.as_deref(), Some(pin.as_str()));
    assert_eq!(config.host_grant_id_for("host-1"), Some(grant.as_str()));
    assert!(config.host_fingerprints.is_empty());
    assert!(config.host_grant_ids.is_empty());
    assert!(core.is_paired());
    assert_eq!(core.default_host().unwrap(), None);
}

#[tokio::test]
async fn removing_a_secondary_cloud_host_keeps_the_primary_pairing() {
    let (core, _cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let mut config = core.current_config().expect("paired profile");
    let pin = config.host_fingerprint.clone().expect("primary pin");
    let grant = config
        .host_grant_id_for("host-2")
        .expect("primary grant")
        .to_owned();
    config.host_fingerprints.insert("host-1".into(), pin);
    config.set_host_grant_id("host-1", &grant);
    core.config_store().save(&config).unwrap();
    *core.config.write().unwrap() = Some(config);
    core.set_default_host("host-2").unwrap();

    core.remove_cloud_host("host-1").await.expect("remove");
    let config = core.current_config().expect("primary pairing remains");
    assert_eq!(config.host_id, "host-2");
    assert!(config.host_fingerprints.is_empty());
    assert!(config.host_grant_ids.is_empty());
    assert_eq!(core.default_host().unwrap().as_deref(), Some("host-2"));
}

/// Once another device removes this installation, Cloud answers pairing with
/// global `403 device_revoked`. Core keeps the local identity for review (the
/// documented "revocation preserves identity" rule), but `forget_device` is
/// still guarded by the stale local pairing while `forget_local_device` is the
/// reset that creates a fresh identity. This records the Core behaviour the
/// Cloud revoked-device UX must rely on.
#[tokio::test]
async fn cloud_pairing_global_revocation_requires_local_forget_to_reset_identity() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    cloud.lock().unwrap().pairing_device_revoked = true;
    let identity = core.device_identity().unwrap().device_id.clone();

    let denied = core.connect_cloud("host-1").await.unwrap_err();
    assert!(matches!(denied, CoreError::Revoked), "{denied:?}");
    assert!(
        core.is_paired(),
        "a refused pairing keeps the existing local profile for review"
    );
    assert_eq!(
        core.device_identity().unwrap().device_id,
        identity,
        "a global refusal must not silently replace the local identity"
    );
    assert!(
        matches!(core.forget_device(), Err(CoreError::Conflict(_))),
        "device-mode forget is guarded by the still-configured local pairing"
    );
    core.forget_local_device()
        .expect("local-only reset must remain available");
    assert!(!core.is_paired());
    assert_ne!(
        core.device_identity().unwrap().device_id,
        identity,
        "the reset creates a fresh identity for a new pairing"
    );
}

#[tokio::test]
async fn cloud_devices_marks_only_the_current_installation() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let current = core.device_identity().unwrap().device_id.clone();
    cloud.lock().unwrap().reported_device_id = Some(current.clone());

    let directory = core.cloud_devices().await.expect("device directory");

    assert_eq!(directory.limit, 5);
    assert_eq!(directory.active_count, 2);
    assert_eq!(directory.clients.len(), 2);
    let current_row = directory
        .clients
        .iter()
        .find(|device| device.client_id == current)
        .expect("current installation listed");
    assert!(current_row.is_current);
    assert_eq!(current_row.device_name, "Current iPhone");
    assert_eq!(current_row.platform, "ios");
    assert_eq!(current_row.created_at, "2026-12-20T00:00:00Z");
    assert_eq!(current_row.last_seen_at, "2026-12-23T00:00:00Z");
    let other = directory
        .clients
        .iter()
        .find(|device| device.client_id == "device-other")
        .expect("other installation listed");
    assert!(!other.is_current);
}

#[tokio::test]
async fn revoking_another_client_keeps_the_current_account_session() {
    let (core, cloud, _regional, _access, _account, _directory) =
        cloud_core_for_revocation_test().await;
    let current = core.device_identity().unwrap().device_id.clone();
    cloud.lock().unwrap().reported_device_id = Some(current.clone());
    let session = core.current_cloud_session_id().unwrap();

    let outcome = core
        .revoke_cloud_device("device-other")
        .await
        .expect("revoke another installation");
    assert_eq!(outcome.state, cloud_pairing::CloudRevocationState::Revoked);
    assert!(core.account_status().unwrap().is_some());
    assert_eq!(core.current_cloud_session_id().unwrap(), session);
    assert!(core.is_paired());
    assert_eq!(core.device_identity().unwrap().device_id, current);
    assert_eq!(
        cloud.lock().unwrap().client_revocation_requests,
        vec!["device-other".to_owned()]
    );
}
