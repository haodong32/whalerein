use super::*;
use crate::api::test_support::{FakeAccess, FakeHost, MockResponse, MockServer};
use prost::Message;

async fn interrupted_pairing() -> (tempfile::TempDir, Core, MockServer, String) {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = super::super::test_support::core(dir.path());
    let (server, uri) = lost_finish_fixture().await;
    assert!(core
        .pair(&uri, |_| PairingDecision::approve())
        .await
        .is_err());
    assert!(!core.is_paired());
    (dir, core, server, uri)
}

async fn lost_finish_fixture() -> (MockServer, String) {
    let host = Arc::new(Mutex::new(FakeHost::new()));
    let receipt = Arc::new(Mutex::new(None::<(Vec<u8>, Vec<u8>)>));
    let server = MockServer::start(Arc::new(move |request| {
        let finish = serde_json::from_slice::<PairingClaimRequest>(&request.body)
            .ok()
            .filter(|claim| claim.phase == PairingPhase::Finish as i32);
        if let Some(claim) = finish {
            let mut receipt = receipt.lock().unwrap();
            if let Some((proof, body)) = receipt.as_ref() {
                assert!(
                    proof == &claim.encode_to_vec(),
                    "recovery changed the original FINISH"
                );
                return MockResponse {
                    status: 200,
                    body: body.clone(),
                    delay_ms: 0,
                };
            }
            let reply = host.lock().unwrap().handle(request);
            assert_eq!(reply.status, 200);
            *receipt = Some((claim.encode_to_vec(), reply.body));
            return MockResponse::empty(503);
        }
        host.lock().unwrap().handle(request)
    }))
    .await;
    let encoded: String =
        url::form_urlencoded::byte_serialize(server.url().as_str().as_bytes()).collect();
    let uri = format!("whalerein://pair?v=1&access={encoded}&host=host-1&token=one-time-token");
    (server, uri)
}

#[tokio::test]
async fn configured_standalone_recovers_original_pairing_without_the_invitation() {
    let (_server, uri) = lost_finish_fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("standalone.toml");
    Core::write_config(
        &file,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets = Arc::new(crate::api::MemorySecretStore::new());
    let client = Core::open(&file, secrets.clone()).unwrap();
    assert!(client
        .connect_standalone(&uri, |_| PairingDecision::approve())
        .await
        .is_err());
    let (id, host) = client.pending_standalone_pairing().unwrap().unwrap();
    assert!(client.default_host().unwrap().is_none());
    let restored = Core::open(&file, secrets).unwrap();
    assert!(restored.has_standalone_pairing_operation(&id).unwrap());
    let outcome = restored.recover_standalone_pairing(&id).await.unwrap();
    assert_eq!(outcome.host_id, host);
    assert_eq!(outcome.operation_id.as_deref(), Some(id.as_str()));
    assert_eq!(
        restored.default_host().unwrap().as_deref(),
        Some(host.as_str())
    );
    assert!(restored.pending_standalone_pairing().unwrap().is_none());
    assert!(restored.has_standalone_pairing_operation(&id).unwrap());
    assert_eq!(
        restored.recover_standalone_pairing(&id).await.unwrap(),
        outcome
    );
}

#[tokio::test]
async fn restart_resumes_confirmed_finish_and_keeps_secrets_out_of_config() {
    let (dir, core, _server, _uri) = interrupted_pairing().await;
    let restarted = Core::new(core.options.clone()).unwrap();
    let outcome = restarted.resume_pairing().await.unwrap();
    assert!(restarted.is_paired());
    let token = load_device_token(&core.options.secrets, &outcome.device_id)
        .unwrap()
        .unwrap();
    let config = std::fs::read(dir.path().join("config.json")).unwrap();
    assert!(!config
        .windows(token.len())
        .any(|part| part == token.as_bytes()));
    assert!(restarted
        .load_pending_pairing(&outcome.device_id)
        .unwrap()
        .is_none());
    assert!(matches!(
        restarted.resume_pairing().await,
        Err(CoreError::Conflict(_))
    ));
}

#[tokio::test]
async fn configured_standalone_recovery_accepts_an_uppercase_pending_pin() {
    let (_server, uri) = lost_finish_fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("standalone.toml");
    Core::write_config(
        &file,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets = Arc::new(crate::api::MemorySecretStore::new());
    let client = Core::open(&file, secrets).unwrap();
    assert!(client
        .connect_standalone(&uri, |_| PairingDecision::approve())
        .await
        .is_err());
    let (id, host) = client.pending_standalone_pairing().unwrap().unwrap();
    let device_id = client.device_identity().unwrap().device_id.clone();
    let mut pending = client.load_pending_pairing(&device_id).unwrap().unwrap();
    let normalized = pending.config.host_fingerprint.clone().unwrap();
    pending.config.host_fingerprint = Some(normalized.to_ascii_uppercase());
    client
        .options
        .secrets
        .save(
            &keys::pending_pairing(&device_id),
            &serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();

    let recovered = client.recover_standalone_pairing(&id).await.unwrap();
    assert_eq!(recovered.host_id, host);
    assert!(recovered.fingerprint.eq_ignore_ascii_case(&normalized));
    // A retained receipt must also confirm against the same Host identity.
    let repeated = client.recover_standalone_pairing(&id).await.unwrap();
    assert_eq!(repeated, recovered);
}

#[tokio::test]
async fn another_endpoint_cannot_replace_uncertain_pairing() {
    let (_dir, core, _server, uri) = interrupted_pairing().await;
    let changed = uri.replace("host=host-1", "host=host-2");
    assert!(matches!(
        core.pair(&changed, |_| PairingDecision::approve()).await,
        Err(CoreError::Conflict(_))
    ));
    assert!(matches!(
        core.pair(&uri, |_| PairingDecision::reject()).await,
        Err(CoreError::PairingCancelled)
    ));
    assert!(matches!(
        core.pair(&uri, |_| PairingDecision::expect("ff".repeat(32)))
            .await,
        Err(CoreError::FingerprintMismatch { .. })
    ));
    core.pair(&uri, |_| PairingDecision::approve())
        .await
        .unwrap();
}

#[tokio::test]
async fn pending_pairing_rejects_changed_device_key_and_corrupt_secret() {
    let (_dir, core, _server, _uri) = interrupted_pairing().await;
    let guard = core.identity_lock().unwrap();
    let identity = core.device_identity_locked(&guard).unwrap();
    let mut pending = core
        .load_pending_pairing(&identity.device_id)
        .unwrap()
        .unwrap();
    pending.device_public_key = vec![0; 32];
    assert!(matches!(
        core.resume_pending_pairing(pending, &identity).await,
        Err(CoreError::Security(_))
    ));
    core.options
        .secrets
        .save(&keys::pending_pairing(&identity.device_id), b"invalid")
        .unwrap();
    assert!(matches!(
        core.load_pending_pairing(&identity.device_id),
        Err(CoreError::Security(_))
    ));
}

#[tokio::test]
async fn empty_pairing_state_and_corrupt_receipts_are_explicit() {
    let directory = tempfile::tempdir().unwrap();
    let (core, _) = super::super::test_support::core(directory.path());
    assert!(core.pending_standalone_pairing().unwrap().is_none());
    assert!(core.pairing_history().unwrap().is_empty());
    let operation = Core::new_command_id();
    assert!(!core.has_standalone_pairing_operation(&operation).unwrap());
    assert!(!core.has_standalone_pairing_operation("bad-id").unwrap());
    assert!(matches!(
        core.recover_standalone_pairing(&operation).await,
        Err(CoreError::NotFound(_))
    ));

    core.options
        .secrets
        .save(&standalone_receipt(&operation), b"not a receipt")
        .unwrap();
    let error = core
        .recover_standalone_pairing(&operation)
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        CoreError::Security(message) if message.contains("invalid Standalone pairing receipt")
    ));
}

/// An in-process Access fixture whose public origin carries a path long enough
/// to exceed the persisted-configuration URL bound while still fitting in the
/// invitation URI. The handler strips that base path so the fake sees the same
/// canonical routes as a real server mounted under the prefix.
async fn over_limit_invitation_fixture(
    access_url_len: usize,
) -> (MockServer, String, String, Arc<Mutex<FakeHost>>) {
    let host = Arc::new(Mutex::new(FakeHost::new()));
    let handler_host = host.clone();
    let server = MockServer::start(Arc::new(move |mut request| {
        if let Some(index) = request.path.find("/v1/") {
            request.path = request.path[index..].to_owned();
        }
        handler_host.lock().unwrap().handle(request)
    }))
    .await;
    let base = server.url();
    let prefix = base.as_str();
    let path_len = access_url_len
        .checked_sub(prefix.len())
        .expect("fixture URL must exceed the server origin");
    let long_access = format!("{prefix}{}", "a".repeat(path_len));
    let ws = format!("ws://{}/v1/ws", base.authority());
    let encode = |value: &str| -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    };
    let long_uri = format!(
        "whalerein://pair?v=1&access={}&host=host-1&token=one-time-token&ws={}",
        encode(&long_access),
        encode(&ws),
    );
    let valid_uri = format!(
        "whalerein://pair?v=1&access={}&host=host-1&token=one-time-token&ws={}",
        encode(base.as_str()),
        encode(&ws),
    );
    (server, long_uri, valid_uri, host)
}

#[tokio::test]
async fn over_limit_invitation_access_url_is_rejected_before_any_pairing_side_effect() {
    let (_server, long_uri, valid_uri, host) = over_limit_invitation_fixture(2049).await;
    let directory = tempfile::tempdir().unwrap();
    let (client, secrets) = super::super::test_support::core(directory.path());
    let device_id = client.device_identity().unwrap().device_id.clone();

    let error = client
        .pair(&long_uri, |_| PairingDecision::approve())
        .await
        .unwrap_err();
    assert!(
        matches!(error, CoreError::InvitationInvalid),
        "an over-limit Access URL must be rejected as an invalid invitation: {error:?}"
    );
    {
        let host = host.lock().unwrap();
        assert_eq!(
            host.pair_hello_calls, 0,
            "rejected invitation reached HELLO"
        );
        assert_eq!(
            host.pair_finish_calls, 0,
            "rejected invitation reached FINISH"
        );
    }
    assert!(client.current_config().is_none());
    assert!(secrets
        .load(&keys::pending_pairing(&device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&keys::cache_key(&device_id))
        .unwrap()
        .is_none());

    // A rejected invitation must not wedge the profile: a valid invitation
    // still pairs afterwards.
    let outcome = client
        .pair(&valid_uri, |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_eq!(outcome.host_id, "host-1");
    assert!(client.is_paired());
}

fn configured_standalone_core() -> (tempfile::TempDir, Core, Arc<dyn SecretStore>) {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("standalone.toml");
    Core::write_config(
        &file,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let client = Core::open(&file, Arc::new(crate::api::MemorySecretStore::new())).unwrap();
    client.ensure_instance_state().unwrap();
    let secrets = client.options.secrets.clone();
    (directory, client, secrets)
}

#[tokio::test]
async fn failed_pairing_config_write_rolls_back_new_secrets_and_keeps_recovery_claim() {
    use crate::configuration::writer::FAULT;
    use whalerein_proto::PairingClaimStatus;

    let access = FakeAccess::start().await;
    access.host.lock().unwrap().standalone_pairing_status = Some(PairingClaimStatus::Committed);
    let (_directory, client, secrets) = configured_standalone_core();
    let device_id = client.device_identity().unwrap().device_id.clone();
    let uri = access.pairing_uri();

    FAULT.with(|fault| fault.set(1));
    let error = client
        .pair(&uri, |_| PairingDecision::approve())
        .await
        .unwrap_err();
    FAULT.with(|fault| fault.set(0));
    assert!(
        matches!(error, CoreError::Configuration(_)),
        "config write failure = {error:?}"
    );
    assert_eq!(access.host.lock().unwrap().pair_finish_calls, 1);
    assert!(!client.is_paired());
    assert!(client.config_store().load().unwrap().is_none());
    assert!(secrets
        .load(&keys::pending_pairing(&device_id))
        .unwrap()
        .is_some());
    // The failed commit must not publish the credential or the cache key it
    // generated; the retained FINISH is the only durable pairing artifact.
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&keys::cache_key(&device_id))
        .unwrap()
        .is_none());

    // The exact retained FINISH replays once configuration can be saved.
    let recovered = client.resume_pairing().await.unwrap();
    assert_eq!(recovered.host_id, "host-1");
    assert_eq!(
        access.host.lock().unwrap().pair_finish_calls,
        1,
        "recovery re-sent FINISH instead of replaying the committed result"
    );
    assert!(client.is_paired());
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_some());
    assert!(secrets
        .load(&keys::cache_key(&device_id))
        .unwrap()
        .is_some());
    assert!(client.load_pending_pairing(&device_id).unwrap().is_none());
}

#[tokio::test]
async fn failed_additional_host_config_write_preserves_primary_secret_and_retries() {
    use crate::configuration::writer::FAULT;
    use whalerein_proto::PairingClaimStatus;

    let access = FakeAccess::start().await;
    access.host.lock().unwrap().standalone_pairing_status = Some(PairingClaimStatus::Committed);
    let (_directory, client, secrets) = configured_standalone_core();
    let uri = access.pairing_uri();
    let first = client
        .pair(&uri, |_| PairingDecision::approve())
        .await
        .unwrap();
    let device_id = first.device_id.clone();
    let token_before = secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .unwrap();
    let config_before = client.config_store().load().unwrap().unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.host_id = "host-2".into();
        host.identity = crate::security::StaticIdentity::generate();
    }
    let second_uri = access.pairing_uri();

    FAULT.with(|fault| fault.set(1));
    let error = client
        .pair(&second_uri, |_| PairingDecision::approve())
        .await
        .unwrap_err();
    FAULT.with(|fault| fault.set(0));
    assert!(
        matches!(error, CoreError::Configuration(_)),
        "config write failure = {error:?}"
    );
    assert_eq!(
        secrets
            .load(&keys::device_token(&device_id))
            .unwrap()
            .as_deref(),
        Some(token_before.as_slice()),
        "a failed add-Host pairing replaced the live profile's credential"
    );
    assert_eq!(
        client.config_store().load().unwrap(),
        Some(config_before),
        "a failed add-Host pairing changed the live profile"
    );
    let pending = client
        .load_pending_pairing(&device_id)
        .unwrap()
        .expect("failed add-Host commit keeps the retained FINISH");
    assert_eq!(pending.config.host_id, "host-2");

    let recovered = client.resume_pairing().await.unwrap();
    assert_eq!(recovered.host_id, "host-2");
    let current = client.current_config().unwrap();
    assert_eq!(current.host_id, "host-1");
    assert!(current.host_fingerprints.contains_key("host-2"));
    assert!(client.load_pending_pairing(&device_id).unwrap().is_none());
}

#[tokio::test]
async fn failed_repair_after_revocation_remains_retryable_and_rolls_back_credentials() {
    use crate::configuration::writer::FAULT;
    use whalerein_proto::PairingClaimStatus;

    let access = FakeAccess::start().await;
    access.host.lock().unwrap().standalone_pairing_status = Some(PairingClaimStatus::Committed);
    let (_directory, client, secrets) = configured_standalone_core();
    let uri = access.pairing_uri();
    let first = client
        .pair(&uri, |_| PairingDecision::approve())
        .await
        .unwrap();
    let device_id = first.device_id.clone();
    client.revoke().await.unwrap();
    assert!(!client.is_paired());
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_none());

    FAULT.with(|fault| fault.set(1));
    let error = client
        .pair(&uri, |_| PairingDecision::approve())
        .await
        .unwrap_err();
    FAULT.with(|fault| fault.set(0));
    assert!(
        matches!(error, CoreError::Configuration(_)),
        "config write failure = {error:?}"
    );
    assert!(!client.is_paired());
    let token_after_failure = secrets.load(&keys::device_token(&device_id)).unwrap();
    let cache_after_failure = secrets.load(&keys::cache_key(&device_id)).unwrap();
    assert!(secrets
        .load(&keys::pending_pairing(&device_id))
        .unwrap()
        .is_some());

    // The repair cleared the confirmed revocation fence before publishing the
    // new profile. Recovery must still accept the retained pending claim at
    // the same epoch instead of wedging with `Revoked`.
    let recovered = client.resume_pairing().await;
    assert!(
        recovered.is_ok(),
        "retry after a failed repair was wedged: {:?}",
        recovered.err()
    );
    let recovered = recovered.unwrap();
    assert_eq!(recovered.host_id, "host-1");
    assert!(client.is_paired());
    assert!(
        token_after_failure.is_none(),
        "failed repair left the new device token stored"
    );
    assert!(
        cache_after_failure.is_none(),
        "failed repair left the new cache key stored"
    );
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_some());
    assert!(client.load_pending_pairing(&device_id).unwrap().is_none());
}

#[tokio::test]
async fn failed_device_token_write_never_publishes_configuration_or_cache_key() {
    use crate::security::{MemorySecretStore, SecretError, SecretStore};
    use std::sync::atomic::{AtomicBool, Ordering};
    use whalerein_proto::PairingClaimStatus;

    struct FailingToken {
        inner: MemorySecretStore,
        fail: AtomicBool,
    }
    impl SecretStore for FailingToken {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
            self.inner.load(key)
        }
        fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
            if key.contains(":device-token:") && self.fail.load(Ordering::SeqCst) {
                return Err(SecretError::Failed);
            }
            self.inner.save(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), SecretError> {
            self.inner.delete(key)
        }
    }

    let access = FakeAccess::start().await;
    access.host.lock().unwrap().standalone_pairing_status = Some(PairingClaimStatus::Committed);
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("standalone.toml");
    Core::write_config(
        &file,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let store = Arc::new(FailingToken {
        inner: MemorySecretStore::new(),
        fail: AtomicBool::new(false),
    });
    let client = Core::open(&file, store.clone()).unwrap();
    client.ensure_instance_state().unwrap();
    let secrets = client.options.secrets.clone();
    let device_id = client.device_identity().unwrap().device_id.clone();

    store.fail.store(true, Ordering::SeqCst);
    let error = client
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap_err();
    assert!(
        matches!(error, CoreError::Security(_)),
        "token persistence failure = {error:?}"
    );
    assert!(!client.is_paired());
    assert!(client.config_store().load().unwrap().is_none());
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_none());
    assert!(
        secrets
            .load(&keys::cache_key(&device_id))
            .unwrap()
            .is_none(),
        "a token save failure must also roll back the cache key created for the attempt"
    );
    assert!(secrets
        .load(&keys::pending_pairing(&device_id))
        .unwrap()
        .is_some());

    store.fail.store(false, Ordering::SeqCst);
    let recovered = client.resume_pairing().await.unwrap();
    assert_eq!(recovered.host_id, "host-1");
    assert!(client.is_paired());
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_some());
    assert!(secrets
        .load(&keys::cache_key(&device_id))
        .unwrap()
        .is_some());
    assert!(client.load_pending_pairing(&device_id).unwrap().is_none());
}

#[tokio::test]
async fn configuration_write_error_after_replace_keeps_installed_profile_and_credentials_consistent(
) {
    use crate::configuration::writer::FAULT;
    use whalerein_proto::PairingClaimStatus;

    let access = FakeAccess::start().await;
    access.host.lock().unwrap().standalone_pairing_status = Some(PairingClaimStatus::Committed);
    let (_directory, client, secrets) = configured_standalone_core();
    let device_id = client.device_identity().unwrap().device_id.clone();

    FAULT.with(|fault| fault.set(3));
    let error = client
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap_err();
    FAULT.with(|fault| fault.set(0));
    assert!(
        matches!(error, CoreError::Configuration(_)),
        "post-rename durability failure = {error:?}"
    );

    // `write_atomically` installs the new document before the failing
    // directory sync. Rolling the credential back would publish a profile
    // whose token is missing or belongs to the previous profile.
    let installed = client
        .config_store()
        .load()
        .unwrap()
        .expect("the replacement document was installed before the error");
    assert_eq!(installed.host_id, "host-1");
    assert!(secrets
        .load(&keys::device_token(&device_id))
        .unwrap()
        .is_some());
    assert!(secrets
        .load(&keys::cache_key(&device_id))
        .unwrap()
        .is_some());
    assert!(secrets
        .load(&keys::pending_pairing(&device_id))
        .unwrap()
        .is_some());

    // The retained FINISH converges the in-process state on retry.
    let recovered = client.resume_pairing().await.unwrap();
    assert_eq!(recovered.host_id, "host-1");
    assert!(client.is_paired());
    assert!(client.load_pending_pairing(&device_id).unwrap().is_none());
}
