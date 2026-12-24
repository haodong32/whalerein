//! Managed (Cloud) channel establishment over SIGMA-I.
//!
//! A managed session carries its Cloud-signed `ScopedAuthority` in Msg 1
//! (`ChannelHello.scoped_authority`) and its App-session `SessionProof` in the
//! `ChannelFinish` payload of Msg 3. The Host stages the permit before replying
//! Msg 2, verifies the proof against that exact staged authority before
//! installing the channel, and the established channel then accepts
//! `proof_expected` requests without any separate Authority relay or
//! post-handshake proof request.

use super::*;
use whalerein_proto::{ChannelFinish, ErrorCode, OnlineStatus, ScopedAuthority, SessionProof};

type SigningKey = ed25519_dalek::SigningKey;

/// Install a trusted Cloud route and pinned authority key, and return both
/// signing keys: the Cloud issuer and the App-session proof key.
fn managed_router(
    router: &HostRouter,
) -> (crate::transport::router::CloudRoute, SigningKey, SigningKey) {
    let route = authority_fixture_route();
    router.set_cloud_route(route.clone());
    let cloud = SigningKey::from_bytes(&[7u8; 32]);
    router.set_authority_public_key(cloud.verifying_key().to_bytes());
    let proof = SigningKey::from_bytes(&[9u8; 32]);
    (route, cloud, proof)
}

fn valid_authority(
    route: &crate::transport::router::CloudRoute,
    cloud: &SigningKey,
    proof_key: &SigningKey,
    session: &str,
) -> ScopedAuthority {
    signed_authority_with_proof_key(
        route,
        cloud,
        "ws-1",
        session,
        proof_key.verifying_key().to_bytes(),
        crate::util::now_unix_ms(),
    )
}

/// Send one Msg 1 carrying raw authority bytes, without asserting anything.
async fn hello_with_authority(
    router: &HostRouter,
    device: &mut Device,
    raw: Vec<u8>,
) -> HostResult {
    device.begin(router.host_id());
    device.scoped_authority = raw;
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    router
        .handle(request("hello", RequestKind::Handshake, device, hello))
        .await
        .unwrap()
}

async fn stage_via_relay(
    router: &HostRouter,
    device: &Device,
    authority: &ScopedAuthority,
) -> HostResult {
    router
        .handle(request(
            "authority",
            RequestKind::Authority,
            device,
            authority.encode_to_vec(),
        ))
        .await
        .unwrap()
}

fn assert_rejected(result: &HostResult, code: ErrorCode, message: &str) {
    assert_eq!(result.status, OnlineStatus::Rejected as i32, "{result:?}");
    assert_eq!(result.error_code, code as i32, "{result:?}");
    assert_eq!(result.error_message, message, "{result:?}");
}

fn assert_no_pending(router: &HostRouter) {
    assert!(
        router
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty(),
        "a rejected Msg 1 must not leave a pending handshake"
    );
}

// ---------------------------------------------------------------------------
// Successful managed flow
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_managed_handshake_stages_msg1_and_installs_after_the_msg3_session_proof() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-managed").await;
    let (route, cloud, proof_key) = managed_router(&router);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-managed");

    // Complete SIGMA-I end to end with no `RequestKind::Authority` relay and no
    // `RequestKind::SessionProof` request: authorization rides Msg 1 and the
    // proof rides Msg 3.
    establish_managed(&router, &mut device, &authority, &proof_key).await;

    assert_eq!(
        router.session_authority_count(),
        1,
        "Msg 1 staged the Cloud-signed authority"
    );
    assert_eq!(router.channel_registry.connected_client_count(), 1);
    assert!(router.has_channel(&device.channel_id));

    // A proof-bound dispatch now succeeds using exactly the permit staged in
    // Msg 1.
    let allowed = proof_query(&router, &mut device, "proof-managed", "session-managed").await;
    assert_eq!(
        allowed.status,
        OnlineStatus::Succeeded as i32,
        "{allowed:?}"
    );

    // The dispatch gate still requires the exact staged session.
    let denied = proof_query(&router, &mut device, "proof-other", "session-other").await;
    assert_rejected(
        &denied,
        ErrorCode::Unauthorized,
        "session authority required",
    );
}

// ---------------------------------------------------------------------------
// Msg 1 authority failures: reject before Msg 2, stage nothing, keep no pending
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unrouted_hello_authority_is_unavailable() {
    let (_hub, router, mut device) = fixture().await;
    let route = authority_fixture_route();
    let cloud = SigningKey::from_bytes(&[7u8; 32]);
    let proof_key = SigningKey::from_bytes(&[9u8; 32]);
    router.set_authority_public_key(cloud.verifying_key().to_bytes());
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");

    let result = hello_with_authority(&router, &mut device, authority.encode_to_vec()).await;
    assert_rejected(
        &result,
        ErrorCode::Unavailable,
        "cloud route is unavailable",
    );
    assert_no_pending(&router);
    assert_eq!(router.session_authority_count(), 0);
}

#[tokio::test]
async fn a_missing_authority_verification_key_is_unavailable() {
    let (_hub, router, mut device) = fixture().await;
    let route = authority_fixture_route();
    router.set_cloud_route(route.clone());
    let cloud = SigningKey::from_bytes(&[7u8; 32]);
    let proof_key = SigningKey::from_bytes(&[9u8; 32]);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");

    let result = hello_with_authority(&router, &mut device, authority.encode_to_vec()).await;
    assert_rejected(
        &result,
        ErrorCode::Unavailable,
        "authority verification key is unavailable",
    );
    assert_no_pending(&router);
    assert_eq!(router.session_authority_count(), 0);
}

#[tokio::test]
async fn an_expired_hello_authority_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let now = crate::util::now_unix_ms();
    let authority = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-1",
        PHONE,
        proof_key.verifying_key().to_bytes(),
        now - 60_000,
        now - 1,
    );

    let result = hello_with_authority(&router, &mut device, authority.encode_to_vec()).await;
    assert_rejected(&result, ErrorCode::Unauthorized, "authority scope invalid");
    assert_no_pending(&router);
    assert_eq!(router.session_authority_count(), 0);
}

#[tokio::test]
async fn a_foreign_scope_hello_authority_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let now = crate::util::now_unix_ms();
    let proof_public = proof_key.verifying_key().to_bytes();

    // Another workspace.
    let foreign_workspace = signed_authority_parts(
        &route,
        &cloud,
        "other-ws",
        "session-1",
        "authority-1",
        PHONE,
        proof_public,
        now,
        now + 30_000,
    );
    let result =
        hello_with_authority(&router, &mut device, foreign_workspace.encode_to_vec()).await;
    assert_rejected(&result, ErrorCode::Unauthorized, "authority scope invalid");
    assert_no_pending(&router);

    // Another Device.
    let foreign_device = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-1",
        "device-2",
        proof_public,
        now,
        now + 30_000,
    );
    let result = hello_with_authority(&router, &mut device, foreign_device.encode_to_vec()).await;
    assert_rejected(&result, ErrorCode::Unauthorized, "authority scope invalid");
    assert_no_pending(&router);
    assert_eq!(router.session_authority_count(), 0);
}

#[tokio::test]
async fn a_forged_hello_authority_signature_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let now = crate::util::now_unix_ms();
    // Correct scope, signed by a key that is not the pinned Cloud issuer.
    let forged_signer = SigningKey::from_bytes(&[42u8; 32]);
    let forged = signed_authority_parts(
        &route,
        &forged_signer,
        "ws-1",
        "session-1",
        "authority-1",
        PHONE,
        proof_key.verifying_key().to_bytes(),
        now,
        now + 30_000,
    );
    assert_ne!(
        cloud.verifying_key().to_bytes(),
        forged_signer.verifying_key().to_bytes()
    );

    let result = hello_with_authority(&router, &mut device, forged.encode_to_vec()).await;
    assert_rejected(
        &result,
        ErrorCode::Unauthorized,
        "authority signature rejected",
    );
    assert_no_pending(&router);
    assert_eq!(router.session_authority_count(), 0);
}

#[tokio::test]
async fn an_undecodable_hello_authority_is_invalid_argument() {
    let (_hub, router, mut device) = fixture().await;
    let (_route, _cloud, _proof_key) = managed_router(&router);

    // 0xff is not a valid protobuf tag, so the byte string cannot be a
    // `ScopedAuthority`.
    let result = hello_with_authority(&router, &mut device, vec![0xff]).await;
    assert_rejected(
        &result,
        ErrorCode::InvalidArgument,
        "authority payload invalid",
    );
    assert_no_pending(&router);
    assert_eq!(router.session_authority_count(), 0);
}

// ---------------------------------------------------------------------------
// Msg 3 proof failures: reject without installing a channel
// ---------------------------------------------------------------------------

/// Run a full managed Msg 1/Msg 2, then send a correctly signed proof that the
/// caller may mutate into an invalid one. Every rejection must leave no
/// channel installed.
async fn assert_proof_rejected(
    router: &HostRouter,
    device: &mut Device,
    authority: &ScopedAuthority,
    proof_key: &SigningKey,
    detail: &str,
    mutate: impl FnOnce(&mut SessionProof),
) {
    let hash = managed_hello(router, device, authority).await;
    let now = crate::util::now_unix_ms();
    let mut proof = session_proof(
        proof_key,
        &authority.session_id,
        router.host_id(),
        &device.id,
        &device.channel_id,
        &hash,
        now,
        now + 30_000,
    );
    mutate(&mut proof);
    let payload = channel_finish_payload(Some(&proof));
    let result = finish_channel(router, device, &payload).await;
    assert_rejected(&result, ErrorCode::Unauthorized, detail);
    assert!(
        !router.has_channel(&device.channel_id),
        "a rejected proof must not install a channel"
    );
    assert_eq!(router.channel_registry.connected_client_count(), 0);
}

#[tokio::test]
async fn a_managed_finish_without_a_session_proof_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");

    let _hash = managed_hello(&router, &mut device, &authority).await;
    // An empty `ChannelFinish` (the legacy empty Msg 3 payload) is not enough
    // once an authority was staged.
    let result = finish_channel(&router, &mut device, &channel_finish_payload(None)).await;
    assert_rejected(&result, ErrorCode::Unauthorized, "session proof required");
    assert!(!router.has_channel(&device.channel_id));
}

#[tokio::test]
async fn a_managed_finish_with_a_mismatched_session_proof_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");

    assert_proof_rejected(
        &router,
        &mut device,
        &authority,
        &proof_key,
        "session proof session mismatch",
        |proof| proof.session_id = "session-other".into(),
    )
    .await;
    assert_proof_rejected(
        &router,
        &mut device,
        &authority,
        &proof_key,
        "session proof host mismatch",
        |proof| proof.host_id = "host-2".into(),
    )
    .await;
    assert_proof_rejected(
        &router,
        &mut device,
        &authority,
        &proof_key,
        "session proof device mismatch",
        |proof| proof.device_id = "device-2".into(),
    )
    .await;
    assert_proof_rejected(
        &router,
        &mut device,
        &authority,
        &proof_key,
        "session proof channel mismatch",
        |proof| proof.channel_id = "channel-2".into(),
    )
    .await;
    assert_proof_rejected(
        &router,
        &mut device,
        &authority,
        &proof_key,
        "session proof transcript mismatch",
        |proof| proof.transcript_hash = vec![7u8; 32],
    )
    .await;
}

#[tokio::test]
async fn a_managed_finish_with_an_out_of_window_session_proof_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");

    assert_proof_rejected(
        &router,
        &mut device,
        &authority,
        &proof_key,
        "session proof window invalid",
        |proof| {
            let now = crate::util::now_unix_ms();
            proof.issued_at_unix_ms = now - 60_000;
            proof.expires_at_unix_ms = now - 1;
        },
    )
    .await;
    // Issued in the future beyond the 5s clock-skew allowance.
    assert_proof_rejected(
        &router,
        &mut device,
        &authority,
        &proof_key,
        "session proof window invalid",
        |proof| {
            let now = crate::util::now_unix_ms();
            proof.issued_at_unix_ms = now + 10_000;
            proof.expires_at_unix_ms = now + 40_000;
        },
    )
    .await;
}

#[tokio::test]
async fn a_managed_finish_with_a_forged_session_proof_signature_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");
    let attacker = SigningKey::from_bytes(&[24u8; 32]);

    let hash = managed_hello(&router, &mut device, &authority).await;
    let now = crate::util::now_unix_ms();
    // Correct scope, window and transcript hash, but signed by the wrong key.
    let proof = session_proof(
        &attacker,
        "session-1",
        router.host_id(),
        &device.id,
        &device.channel_id,
        &hash,
        now,
        now + 30_000,
    );
    let result = finish_channel(&router, &mut device, &channel_finish_payload(Some(&proof))).await;
    assert_rejected(
        &result,
        ErrorCode::Unauthorized,
        "session proof signature rejected",
    );
    assert!(!router.has_channel(&device.channel_id));
}

#[tokio::test]
async fn a_malformed_finish_payload_is_rejected_without_installing() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");

    let _hash = managed_hello(&router, &mut device, &authority).await;
    let result = finish_channel(&router, &mut device, &[0xff]).await;
    assert_rejected(
        &result,
        ErrorCode::InvalidArgument,
        "handshake finish payload invalid",
    );
    assert!(!router.has_channel(&device.channel_id));

    let _hash = managed_hello(&router, &mut device, &authority).await;
    let malformed_proof = ChannelFinish {
        session_proof: vec![0xff],
    }
    .encode_to_vec();
    let result = finish_channel(&router, &mut device, &malformed_proof).await;
    assert_rejected(
        &result,
        ErrorCode::InvalidArgument,
        "session proof payload invalid",
    );
    assert!(!router.has_channel(&device.channel_id));
}

// ---------------------------------------------------------------------------
// Idempotent re-staging and retransmission
// ---------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_authority_restaging_is_idempotent_and_only_an_older_permit_is_superseded() {
    let (_hub, router, device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let now = crate::util::now_unix_ms();
    let proof_public = proof_key.verifying_key().to_bytes();
    let staged_id = |router: &HostRouter| {
        router
            .session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get("session-1")
            .map(|authority| authority.authority_id.clone())
    };

    let permit = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-1",
        PHONE,
        proof_public,
        now,
        now + 30_000,
    );
    let first = stage_via_relay(&router, &device, &permit).await;
    assert_eq!(first.status, OnlineStatus::Succeeded as i32, "{first:?}");
    assert_eq!(staged_id(&router).as_deref(), Some("authority-1"));

    // The very same permit is a successful no-op, not "authority superseded":
    // Access redelivers requests until their reply is acknowledged.
    let duplicate = stage_via_relay(&router, &device, &permit).await;
    assert_eq!(
        duplicate.status,
        OnlineStatus::Succeeded as i32,
        "{duplicate:?}"
    );
    assert_eq!(router.session_authority_count(), 1);
    assert_eq!(staged_id(&router).as_deref(), Some("authority-1"));

    // A genuinely older permit (smaller issued_at) is still superseded.
    let older = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-0",
        PHONE,
        proof_public,
        now - 1_000,
        now + 30_000,
    );
    let superseded = stage_via_relay(&router, &device, &older).await;
    assert_rejected(&superseded, ErrorCode::Unauthorized, "authority superseded");
    assert_eq!(staged_id(&router).as_deref(), Some("authority-1"));

    // An equal issued_at from a different, not older, permit replaces the entry
    // (there is no ordering between distinct Cloud mints in the same tick).
    let same_tick = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-2",
        PHONE,
        proof_public,
        now,
        now + 30_000,
    );
    let replaced = stage_via_relay(&router, &device, &same_tick).await;
    assert_eq!(
        replaced.status,
        OnlineStatus::Succeeded as i32,
        "{replaced:?}"
    );
    assert_eq!(staged_id(&router).as_deref(), Some("authority-2"));

    // A newer permit always wins.
    let renewal = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-3",
        PHONE,
        proof_public,
        now + 1_000,
        now + 30_000,
    );
    let renewed = stage_via_relay(&router, &device, &renewal).await;
    assert_eq!(
        renewed.status,
        OnlineStatus::Succeeded as i32,
        "{renewed:?}"
    );
    assert_eq!(staged_id(&router).as_deref(), Some("authority-3"));
    assert_eq!(router.session_authority_count(), 1);
}

/// The App-session proof key is bound at session creation and immutable for
/// the session (proto `ScopedAuthority.session_proof_public_key`, WIRE
/// Authority: "A renewal never replaces the proof key"). A newer permit that
/// names a different proof key for the same session must not rebind the staged
/// session, whichever staging entry point delivers it.
#[tokio::test]
async fn a_newer_permit_cannot_replace_the_immutable_session_proof_key() {
    let (_hub, router, device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let now = crate::util::now_unix_ms();
    let replacement_key = SigningKey::from_bytes(&[11u8; 32]);
    assert_ne!(
        proof_key.verifying_key().to_bytes(),
        replacement_key.verifying_key().to_bytes()
    );
    let staged_key = |router: &HostRouter| {
        router
            .session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get("session-1")
            .map(|authority| authority.session_proof_public_key.clone())
    };

    let first = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-1",
        PHONE,
        proof_key.verifying_key().to_bytes(),
        now,
        now + 30_000,
    );
    let staged = stage_via_relay(&router, &device, &first).await;
    assert_eq!(staged.status, OnlineStatus::Succeeded as i32, "{staged:?}");
    assert_eq!(
        staged_key(&router),
        Some(proof_key.verifying_key().to_bytes().to_vec())
    );

    // A strictly newer permit that changes the immutable proof key is refused
    // instead of silently rebinding the session.
    let rebinding = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-2",
        PHONE,
        replacement_key.verifying_key().to_bytes(),
        now + 1_000,
        now + 31_000,
    );
    let rejected = stage_via_relay(&router, &device, &rebinding).await;
    assert_rejected(
        &rejected,
        ErrorCode::Unauthorized,
        "authority proof key changed",
    );
    assert_eq!(
        staged_key(&router),
        Some(proof_key.verifying_key().to_bytes().to_vec()),
        "the staged session proof key must not be replaced"
    );

    // The same rule also protects the brand-new-channel staging path (Msg 1).
    let mut hello_device = device;
    hello_device.begin(router.host_id());
    hello_device.scoped_authority = rebinding.encode_to_vec();
    let hello = hello_device.hello(router.host_id(), ROUTING_VERSION);
    let result = router
        .handle(request(
            "hello-rebind",
            RequestKind::Handshake,
            &hello_device,
            hello,
        ))
        .await
        .unwrap();
    assert_rejected(
        &result,
        ErrorCode::Unauthorized,
        "authority proof key changed",
    );
    assert_no_pending(&router);
    assert_eq!(
        staged_key(&router),
        Some(proof_key.verifying_key().to_bytes().to_vec()),
        "a rejected Msg 1 must leave the staged key unchanged"
    );
}

#[tokio::test]
async fn a_retransmitted_managed_hello_restarts_the_pending_handshake() {
    let (_hub, router, mut device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let authority = valid_authority(&route, &cloud, &proof_key, "session-1");

    device.begin(router.host_id());
    device.scoped_authority = authority.encode_to_vec();
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let first = router
        .handle(request(
            "r1",
            RequestKind::Handshake,
            &device,
            hello.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(first.status, OnlineStatus::Succeeded as i32, "{first:?}");
    // The redelivered hello stages the identical permit again: that is a no-op,
    // so the handshake restarts instead of failing on "authority superseded".
    let replay = router
        .handle(request("r2", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(replay.status, OnlineStatus::Succeeded as i32, "{replay:?}");
    assert_eq!(router.session_authority_count(), 1);

    device.finish(&replay.result_body);
    let hash = device.handshake.pre_finish_transcript_hash();
    let now = crate::util::now_unix_ms();
    let proof = session_proof(
        &proof_key,
        "session-1",
        router.host_id(),
        &device.id,
        &device.channel_id,
        &hash,
        now,
        now + 30_000,
    );
    let result = finish_channel(&router, &mut device, &channel_finish_payload(Some(&proof))).await;
    assert_eq!(result.status, OnlineStatus::Succeeded as i32, "{result:?}");
    assert!(router.has_channel(&device.channel_id));
}

// ---------------------------------------------------------------------------
// Relay regression: `POST /v1/hosts/{id}/authority` still stages and renews
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_authority_relay_still_stages_and_renews_exactly_as_before() {
    let (_hub, router, device) = fixture().await;
    let (route, cloud, proof_key) = managed_router(&router);
    let now = crate::util::now_unix_ms();
    let proof_public = proof_key.verifying_key().to_bytes();
    let staged_id = |router: &HostRouter| {
        router
            .session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get("session-1")
            .map(|authority| authority.authority_id.clone())
    };

    // A correctly signed permit for another workspace is still rejected and
    // never staged.
    let foreign = signed_authority_parts(
        &route,
        &cloud,
        "other-workspace",
        "session-1",
        "authority-foreign",
        PHONE,
        proof_public,
        now,
        now + 30_000,
    );
    let rejected = stage_via_relay(&router, &device, &foreign).await;
    assert_rejected(
        &rejected,
        ErrorCode::Unauthorized,
        "authority scope invalid",
    );
    assert_eq!(router.session_authority_count(), 0);

    let permit = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-1",
        PHONE,
        proof_public,
        now,
        now + 30_000,
    );
    let staged = stage_via_relay(&router, &device, &permit).await;
    assert_eq!(staged.status, OnlineStatus::Succeeded as i32, "{staged:?}");
    assert_eq!(router.session_authority_count(), 1);
    assert_eq!(staged_id(&router).as_deref(), Some("authority-1"));

    // Renewal: a newer permit for the same session replaces the staged one.
    let renewal = signed_authority_parts(
        &route,
        &cloud,
        "ws-1",
        "session-1",
        "authority-2",
        PHONE,
        proof_public,
        now + 1_000,
        now + 31_000,
    );
    let renewed = stage_via_relay(&router, &device, &renewal).await;
    assert_eq!(
        renewed.status,
        OnlineStatus::Succeeded as i32,
        "{renewed:?}"
    );
    assert_eq!(router.session_authority_count(), 1);
    assert_eq!(staged_id(&router).as_deref(), Some("authority-2"));
}
