use super::*;
use crate::api::test_support::{FakeHost, MockResponse, MockServer};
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
