//! Standalone pairing and persisted approval outcomes.

use super::*;

#[tokio::test]
async fn standalone_approval_resumes_the_same_grant_after_host_restart() {
    use whalerein_proto::{PairingClaimResult, PairingClaimStatus, PairingPhase};

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let identity = HostIdentity::generate();
    let router = HostRouter::new(hub.clone(), "host-1", identity.clone());
    let mut device = Device::new();
    let mut claim = finish_standalone(&router, &mut device, "resume-claim").await;
    let id = DeviceId::parse(device.id.clone()).unwrap();
    assert!(hub.transport_peer(&id).unwrap().is_none());
    claim.phase = PairingPhase::Status as i32;
    let call = |claim: &whalerein_proto::PairingClaim| {
        request(
            "resume-status",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        )
    };
    let mut changed = claim.clone();
    changed.device_auth_hash = vec![2u8; 32];
    let wrong = router.handle(call(&changed)).await.unwrap();
    assert_eq!(
        wrong.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    let result = router.handle(call(&claim)).await.unwrap();
    assert_eq!(
        PairingClaimResult::decode(&*result.result_body)
            .unwrap()
            .status(),
        PairingClaimStatus::ApprovedPendingCommit
    );
    assert!(hub.transport_peer(&id).unwrap().is_none());
    drop(router);
    drop(hub);

    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", identity);
    let result = router.handle(call(&claim)).await.unwrap();
    let pending = PairingClaimResult::decode(&*result.result_body).unwrap();
    assert_eq!(pending.status(), PairingClaimStatus::ApprovedPendingCommit);
    assert!(!pending.grant_id.is_empty());
    let original_status = claim.clone();
    claim.phase = PairingPhase::Commit as i32;
    let missing_generation = router.handle(call(&claim)).await.unwrap();
    assert_eq!(
        missing_generation.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    assert!(hub.transport_peer(&id).unwrap().is_none());
    claim.handshake_message.clear();
    claim.grant_generation = 1;
    claim.phase = PairingPhase::Commit as i32;
    for _ in 0..2 {
        let result = router.handle(call(&claim)).await.unwrap();
        let committed = PairingClaimResult::decode(&*result.result_body).unwrap();
        assert_eq!(committed.status(), PairingClaimStatus::Committed);
        assert_eq!(committed.grant_id, pending.grant_id);
    }
    assert_eq!(
        hub.transport_peer(&id).unwrap().unwrap().1,
        pending.grant_id
    );
    assert_eq!(
        router.owner_snapshot(Default::default()).paired_devices[0].display_name,
        "Phone"
    );
    claim.grant_generation = 2;
    let changed = router.handle(call(&claim)).await.unwrap();
    assert_eq!(
        changed.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    router.revoke_device(&device.id).unwrap();
    assert!(hub.transport_peer(&id).unwrap().is_none());
    assert!(router.owner_snapshot(Default::default()).paired_devices[0].revoked);
    let revoked_status = router.handle(call(&original_status)).await.unwrap();
    assert_eq!(
        revoked_status.error_code,
        whalerein_proto::ErrorCode::PairingCommittedUnavailable as i32
    );
}

#[tokio::test]
async fn standalone_rejected_pairing_cannot_commit_or_open_a_channel() {
    use whalerein_proto::{PairingClaimResult, PairingClaimStatus, PairingPhase};
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let mut device = Device::new();
    let mut claim = finish_standalone(&router, &mut device, "reject-claim").await;
    // Rewind the automatically admitted claim so the owner-decision API keeps
    // its rejection regression coverage; a real claim is never pending now.
    hub.store()
        .reset_standalone_claim_state(
            hub.authority().unwrap().authority.as_str(),
            &claim.claim_id,
            PairingClaimStatus::PendingApproval,
            "",
        )
        .unwrap();
    router.decide_pairing(&claim.claim_id, false).unwrap();
    assert!(router
        .owner_snapshot(Default::default())
        .pairing_requests
        .is_empty());
    claim.phase = PairingPhase::Status as i32;
    let response = router
        .handle(request(
            "denied-status",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        PairingClaimResult::decode(&*response.result_body)
            .unwrap()
            .status(),
        PairingClaimStatus::Rejected
    );
    claim.phase = PairingPhase::Authorize as i32;
    let response = router
        .handle(request(
            "denied-auth",
            RequestKind::PairingAuthorize,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.error_code,
        whalerein_proto::ErrorCode::ApprovalRejected as i32
    );
    assert!(hub
        .transport_peer(&DeviceId::parse(device.id).unwrap())
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn owner_revocation_retry_keeps_the_exact_old_grant_after_host_restart() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let recorder = tokio::spawn(async move {
        let mut results = Vec::new();
        for status in ["503 Service Unavailable", "204 No Content"] {
            let (mut connection, _) = listener.accept().await.unwrap();
            results.push(read_http_request(&mut connection).await.unwrap());
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            connection.write_all(response.as_bytes()).await.unwrap();
        }
        results
    });
    let state = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(state.path())).unwrap();
    let authority = AuthorityId::standalone("fixture").unwrap();
    hub.set_authority(authority.clone(), ServiceMode::Standalone)
        .unwrap();
    let identity = HostIdentity::generate();
    let access = crate::transport::access::AccessClient::new(origin);
    let router = HostRouter::new(hub.clone(), "host-1", identity.clone());
    router.set_access(access.clone());
    let mut device = Device::new();
    let first = pair_standalone(&router, &mut device, "original-claim", 1).await;
    device.grant_generation = 1;
    establish(&router, &mut device).await;
    assert_eq!(router.owner_snapshot(Default::default()).clients.len(), 1);

    let (_, duplicate) =
        exchange_standalone(&router, &mut device, "already-paired", "different-hash").await;
    assert_eq!(
        duplicate.error_code,
        whalerein_proto::ErrorCode::PairingFenced as i32
    );
    assert!(router
        .owner_snapshot(Default::default())
        .pairing_requests
        .is_empty());
    assert_eq!(
        hub.transport_peer(&DeviceId::parse(&device.id).unwrap())
            .unwrap()
            .unwrap()
            .1,
        first
    );

    router.revoke_device(&device.id).unwrap();
    assert!(router.owner_snapshot(Default::default()).clients.is_empty());
    let refused = try_handshake(&router, &mut device, "reconnect-with-revoked-grant").await;
    assert_eq!(
        refused.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    router.flush_owner_revocations().await;
    assert_eq!(
        hub.store()
            .owner_revocations(authority.as_str())
            .unwrap()
            .len(),
        1
    );
    drop(router);
    drop(hub);

    let hub = Hub::open(HubConfig::new(state.path())).unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", identity);
    router.set_access(access);
    let second = pair_standalone(&router, &mut device, "renewed-claim", 2).await;
    assert_ne!(first, second);
    router.flush_owner_revocations().await;
    assert!(hub
        .store()
        .owner_revocations(authority.as_str())
        .unwrap()
        .is_empty());
    let current = hub
        .transport_peer(&DeviceId::parse(&device.id).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(current.1, second);
    let requests = tokio::time::timeout(Duration::from_secs(3), recorder)
        .await
        .unwrap()
        .unwrap();
    let key = VerifyingKey::from_bytes(&router.identity.authorization_public_key()).unwrap();
    for wire in requests {
        assert!(wire.starts_with(b"POST /v1/hosts/host-1/devices/phone/revocation "));
        let value: serde_json::Value = serde_json::from_slice(request_body_bytes(&wire)).unwrap();
        assert_eq!(value["grantId"], first);
        assert_eq!(value["grantGeneration"], "1");
        let timestamp = value["signedAtUnixMs"].as_str().unwrap();
        let signature = STANDARD
            .decode(value["signature"].as_str().unwrap())
            .unwrap();
        let signature = Signature::from_slice(&signature).unwrap();
        let message = format!("whalerein/v1/host-auth|revoke|host-1|phone|{first}|1|{timestamp}");
        key.verify(message.as_bytes(), &signature).unwrap();
    }
}

#[tokio::test]
async fn expired_standalone_request_cannot_be_approved_or_polled_as_pending() {
    use whalerein_proto::PairingPhase;
    let state = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(state.path())).unwrap();
    let authority = AuthorityId::standalone("fixture").unwrap();
    hub.set_authority(authority.clone(), ServiceMode::Standalone)
        .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let mut device = Device::new();
    let mut claim = finish_standalone(&router, &mut device, "expired-claim").await;
    claim.phase = PairingPhase::Status as i32;
    let expired = router
        .standalone_pairing(
            &request(
                "expired-status",
                RequestKind::PairingClaim,
                &device,
                claim.encode_to_vec(),
            ),
            &claim,
            PairingPhase::Status,
            claim.expires_at_unix_ms,
        )
        .unwrap();
    let response = whalerein_proto::PairingClaimResult::decode(&*expired.result_body).unwrap();
    assert_eq!(
        response.status(),
        whalerein_proto::PairingClaimStatus::Expired
    );
    assert!(response.grant_id.is_empty());
    hub.store()
        .prune_standalone_claims(authority.as_str(), claim.expires_at_unix_ms)
        .unwrap();
    assert!(router
        .owner_snapshot(Default::default())
        .pairing_requests
        .is_empty());
    assert!(router.decide_pairing(&claim.claim_id, true).is_err());
    claim.phase = PairingPhase::Status as i32;
    let result = router
        .handle(request(
            "expired-poll",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Expired as i32
    );
}

#[tokio::test]
async fn a_standalone_invitation_binds_only_one_proved_claim() {
    use whalerein_proto::{ErrorCode, PairingClaimResult, PairingClaimStatus};
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(
        AuthorityId::standalone("fixture").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let mut first = Device::new();
    finish_standalone(&router, &mut first, "original").await;
    let mut other = Device::new();
    other.id = "another-device".into();
    let (_, rejected) = exchange_standalone(&router, &mut other, "replay", "hash-original").await;
    assert_eq!(rejected.error_code, ErrorCode::PairingFenced as i32);
    let pending = router.owner_snapshot(Default::default());
    assert!(
        pending.pairing_requests.is_empty(),
        "an admitted claim never creates an owner approval prompt"
    );
    assert_eq!(
        hub.store()
            .standalone_claim(hub.authority().unwrap().authority.as_str(), "original",)
            .unwrap()
            .unwrap()
            .status,
        PairingClaimStatus::ApprovedPendingCommit
    );
    assert!(pending.paired_devices.is_empty());

    let db = rusqlite::Connection::open(router.hub.store().path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_owner_storage BEFORE INSERT ON standalone_claims_pq
         BEGIN SELECT RAISE(ABORT, 'fixture storage failure'); END;",
    )
    .unwrap();
    let (_, failed) =
        exchange_standalone(&router, &mut other, "storage-failed", "another-hash").await;
    assert_eq!(failed.error_code, ErrorCode::Internal as i32);
    db.execute_batch("DROP TRIGGER reject_owner_storage;")
        .unwrap();
    let (_, retry) = exchange_standalone(&router, &mut other, "new-claim", "another-hash").await;
    assert_eq!(
        PairingClaimResult::decode(&*retry.result_body)
            .unwrap()
            .status(),
        PairingClaimStatus::ApprovedPendingCommit,
    );
    assert!(
        router
            .owner_snapshot(Default::default())
            .pairing_requests
            .is_empty(),
        "every admitted claim skips the owner approval queue"
    );
}

#[tokio::test]
async fn pairing_rejects_malformed_expired_and_out_of_phase_claims() {
    use whalerein_proto::{ErrorCode, PairingClaim, PairingPhase};

    let (_hub, router, device) = fixture().await;
    let claim = |phase: PairingPhase, token: &str| PairingClaim {
        claim_id: "claim-1".into(),
        token_hash: token.into(),
        phase: phase as i32,
        handshake_message: Vec::new(),
        device_id: PHONE.into(),
        ..Default::default()
    };

    let malformed = router
        .handle(request(
            "pairing-malformed",
            RequestKind::PairingClaim,
            &device,
            vec![9, 9, 9],
        ))
        .await
        .unwrap();
    assert_eq!(malformed.error_code, ErrorCode::InvalidArgument as i32);

    router.set_revocations_pending(true);
    let gated = router
        .handle(request(
            "pairing-gated",
            RequestKind::PairingClaim,
            &device,
            claim(PairingPhase::Hello, "token-hash").encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(gated.error_code, ErrorCode::RevocationsPending as i32);
    router.set_revocations_pending(false);

    let mut expired = claim(PairingPhase::Hello, "token-hash");
    expired.expires_at_unix_ms = 1;
    let response = router
        .handle(request(
            "pairing-expired",
            RequestKind::PairingClaim,
            &device,
            expired.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(response.error_code, ErrorCode::Expired as i32);

    let separated = claim(PairingPhase::Hello, "token|hash");
    let response = router
        .handle(request(
            "pairing-separator",
            RequestKind::PairingClaim,
            &device,
            separated.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(response.error_code, ErrorCode::InvalidArgument as i32);

    let mut no_claim = claim(PairingPhase::Hello, "token-hash");
    no_claim.claim_id.clear();
    let response = router
        .handle(request(
            "pairing-no-claim",
            RequestKind::PairingClaim,
            &device,
            no_claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(response.error_code, ErrorCode::InvalidArgument as i32);

    for unsafe_device in [".", "..", r"a\b"] {
        let mut path_unsafe = claim(PairingPhase::Hello, "token-hash");
        path_unsafe.device_id = unsafe_device.to_string();
        let response = router
            .handle(request(
                "pairing-path-unsafe-device",
                RequestKind::PairingClaim,
                &device,
                path_unsafe.encode_to_vec(),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.error_code,
            ErrorCode::InvalidArgument as i32,
            "path-unsafe Device id {unsafe_device:?} reached pairing"
        );
    }

    let response = router
        .handle(request(
            "pairing-no-hello",
            RequestKind::PairingClaim,
            &device,
            claim(PairingPhase::Hello, "token-hash").encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(response.error_code, ErrorCode::InvalidArgument as i32);

    let response = router
        .handle(request(
            "pairing-unspecified",
            RequestKind::PairingClaim,
            &device,
            claim(PairingPhase::Unspecified, "token-hash").encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(response.error_code, ErrorCode::UnsupportedCapability as i32);

    let mut finish = claim(PairingPhase::Finish, "token-hash");
    finish.handshake_message = vec![1, 2, 3];
    let response = router
        .handle(request(
            "pairing-no-pending",
            RequestKind::PairingClaim,
            &device,
            finish.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(response.error_code, ErrorCode::Unauthorized as i32);
    assert_eq!(response.error_message, "pairing claim is not pending");
}

#[tokio::test]
async fn a_closed_pairing_window_fences_finish_without_staging_an_approval() {
    use whalerein_proto::ErrorCode;
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    let authority = AuthorityId::standalone("fixture").unwrap();
    hub.set_authority(authority.clone(), ServiceMode::Standalone)
        .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    // The desktop shell has its Pairing window attached but no invitation is
    // active: the window was closed before this scan finished.
    router.set_pairing_completion_hook(Some(Arc::new(|_| {})));
    let mut device = Device::new();
    let (claim, result) =
        exchange_standalone_with_window(&router, &mut device, "late-scan", "hash-late-scan", None)
            .await;
    assert_eq!(result.error_code, ErrorCode::PairingFenced as i32);
    // A fenced FINISH leaves nothing for an owner to approve.
    assert!(hub
        .store()
        .standalone_claim(authority.as_str(), &claim.claim_id)
        .unwrap()
        .is_none());
    assert!(router
        .owner_snapshot(Default::default())
        .pairing_requests
        .is_empty());
    assert!(hub
        .store()
        .pending_standalone_claims(authority.as_str(), crate::util::now_unix_ms())
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn an_open_window_admits_the_claim_and_notifies_the_local_owner() {
    use std::sync::Mutex;

    use whalerein_proto::{ErrorCode, PairingClaimResult, PairingClaimStatus};
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    let authority = AuthorityId::standalone("fixture").unwrap();
    hub.set_authority(authority.clone(), ServiceMode::Standalone)
        .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let completions = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&completions);
    router.set_pairing_completion_hook(Some(Arc::new(move |completion| {
        sink.lock().unwrap().push(completion);
    })));

    let mut device = Device::new();
    let (claim, result) =
        exchange_standalone(&router, &mut device, "open-window", "hash-open-window").await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let approved = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert_eq!(approved.status(), PairingClaimStatus::ApprovedPendingCommit);
    assert!(approved.authorized);
    assert!(!approved.grant_id.is_empty());
    assert_eq!(
        hub.store()
            .standalone_claim(authority.as_str(), &claim.claim_id)
            .unwrap()
            .unwrap()
            .status,
        PairingClaimStatus::ApprovedPendingCommit
    );
    // The window owner is told once, with the device-reported name.
    {
        let completions = completions.lock().unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].device_id, device.id);
        assert_eq!(completions[0].display_name, "Phone");
    }

    // The invitation stays single use: a claim presented after the window is
    // gone is fenced even when a stale QR carries the same token.
    let mut other = Device::new();
    other.id = "another-device".into();
    let (_, rejected) =
        exchange_standalone_with_window(&router, &mut other, "replay", "hash-open-window", None)
            .await;
    assert_eq!(rejected.error_code, ErrorCode::PairingFenced as i32);
    assert_eq!(completions.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_embedded_host_without_an_owner_window_keeps_the_manual_decision() {
    use whalerein_proto::{PairingClaimStatus, PairingPhase};
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    let authority = AuthorityId::standalone("fixture").unwrap();
    hub.set_authority(authority.clone(), ServiceMode::Standalone)
        .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    // No completion hook: this is the integration-harness/CLI composition, which
    // keeps deciding claims through the owner API.
    router.set_active_pairing_token(None);
    let mut device = Device::new();
    let (claim, result) = exchange_standalone_with_window(
        &router,
        &mut device,
        "headless",
        "hash-headless",
        Some("hash-headless".into()),
    )
    .await;
    assert_eq!(
        whalerein_proto::PairingClaimResult::decode(result.result_body.as_slice())
            .unwrap()
            .status(),
        PairingClaimStatus::PendingApproval
    );
    assert_eq!(
        router.owner_snapshot(Default::default()).pairing_requests[0].claim_id,
        claim.claim_id
    );
    router.decide_pairing(&claim.claim_id, true).unwrap();
    let mut status = claim.clone();
    status.phase = PairingPhase::Status as i32;
    let reply = router
        .handle(request(
            "headless-status",
            RequestKind::PairingClaim,
            &device,
            status.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        whalerein_proto::PairingClaimResult::decode(reply.result_body.as_slice())
            .unwrap()
            .status(),
        PairingClaimStatus::ApprovedPendingCommit
    );
}
