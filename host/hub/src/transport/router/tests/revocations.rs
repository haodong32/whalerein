//! Device revocation and Access replay fences.

use super::super::OverflowSignal;
use super::*;

#[tokio::test]
async fn a_revocation_notice_drops_the_channel_and_acks() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let notice = whalerein_proto::RevocationNotice {
        replay_id: "replay-1".into(),
        device_ids: vec![PHONE.into()],
        r#final: true,
        revoked_at_unix_ms: 1,
        grant_generations: Default::default(),
    };
    let result = router
        .handle(request(
            "rev-1",
            RequestKind::Revocation,
            &device,
            notice.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let ack = whalerein_proto::RevocationAck::decode(result.result_body.as_slice()).unwrap();
    assert_eq!(ack.replay_id, "replay-1");
    assert_eq!(router.channel_count(), 0);
    assert!(
        router
            .handle(request(
                "rev-bad",
                RequestKind::Revocation,
                &device,
                vec![9, 9, 9]
            ))
            .await
            .unwrap()
            .error_code
            == whalerein_proto::ErrorCode::InvalidArgument as i32
    );
}

#[tokio::test]
async fn a_revoked_device_cannot_rehandshake_or_rewatch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let _watch = open_watch(&router, &mut device, "q-rev-watch", &session).await;

    let result = apply_revocation(
        &router,
        &device,
        "replay-final",
        &[PHONE],
        true,
        &[(PHONE, 1)],
    )
    .await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    assert!(!router.revocations_pending());
    assert_eq!(router.channel_count(), 0);
    assert!(router.active_watch_ids().is_empty());
    assert!(
        hub.transport_peer(&DeviceId::parse(PHONE).unwrap())
            .unwrap()
            .is_none(),
        "the active grant and its transport key are revoked"
    );
    assert!(matches!(
        hub.catalog(&DeviceId::parse(PHONE).unwrap()),
        Err(crate::HubError::Revoked)
    ));

    // A revoked Device cannot open a replacement channel.
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let result = router
        .handle(request("h-revoked", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );

    // Nor can it revive a watch over the old channel.
    let result = query_host(
        &router,
        &mut device,
        "q-revoked-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session,
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn a_revoked_standalone_device_can_pair_again_with_a_fresh_grant() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let (outbox, _receiver) = tokio::sync::mpsc::channel(512);
    router.set_outbox(outbox, Arc::new(OverflowSignal::new()));
    let mut device = Device::new();
    attach_shared(&hub, "reg-a").await;

    // First Standalone pairing: Access commits generation one.
    let first = pair_standalone(&router, &mut device, "claim-1", 1).await;
    device.grant_generation = 1;
    device.keys = None;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first_watch = open_watch(&router, &mut device, "q-watch-1", &session).await;
    assert!(!first_watch.is_empty());

    // Revoking that generation drops its channel and watch.
    let revoked = apply_revocation(
        &router,
        &device,
        "revoke-gen-1",
        &[PHONE],
        true,
        &[(PHONE, 1)],
    )
    .await;
    assert_eq!(
        revoked.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{revoked:?}"
    );
    assert!(router.active_watch_ids().is_empty());
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_none());

    // The revoked generation stays fenced.
    let denied = try_handshake(&router, &mut device, "h-revoked-gen-1").await;
    assert_eq!(
        denied.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );

    // Re-pairing commits a newer generation, which supersedes the old fence.
    let second = pair_standalone(&router, &mut device, "claim-2", 2).await;
    assert_ne!(first, second);
    device.grant_generation = 2;
    device.keys = None;
    establish(&router, &mut device).await;
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_some());
    let session = only_session(&router, &mut device).await;
    let second_watch = open_watch(&router, &mut device, "q-watch-2", &session).await;
    assert!(!second_watch.is_empty());

    // Revoking the new generation fences it again.
    let revoked = apply_revocation(
        &router,
        &device,
        "revoke-gen-2",
        &[PHONE],
        true,
        &[(PHONE, 2)],
    )
    .await;
    assert_eq!(
        revoked.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{revoked:?}"
    );
    assert!(router.active_watch_ids().is_empty());
    let denied = try_handshake(&router, &mut device, "h-revoked-gen-2").await;
    assert_eq!(
        denied.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    let watch = query_host(
        &router,
        &mut device,
        "q-revoked-watch-gen-2",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session,
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    assert_eq!(watch.status, whalerein_proto::OnlineStatus::Rejected as i32);
    assert_eq!(
        watch.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn a_stale_revocation_preserves_the_repaired_generation() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let (outbox, _receiver) = tokio::sync::mpsc::channel(512);
    router.set_outbox(outbox, Arc::new(OverflowSignal::new()));
    let mut device = Device::new();
    attach_shared(&hub, "reg-a").await;
    let authority = hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();

    // Re-pairing commits generation 2 and installs a channel under it.
    pair_standalone(&router, &mut device, "claim-repaired", 2).await;
    assert_eq!(
        hub.store()
            .installed_generation(&authority, PHONE)
            .expect("installed generation"),
        Some(2),
        "pairing COMMIT persists the generation it activated"
    );
    device.grant_generation = 2;
    device.keys = None;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-stale-watch", &session).await;
    assert_eq!(
        hub.store()
            .installed_generation(&authority, PHONE)
            .expect("installed generation"),
        Some(2)
    );

    // A delayed replay for the replaced generation 1 is acknowledged, but it
    // must not revoke the repaired grant or drop its peer/channel/watch.
    let stale = apply_revocation(
        &router,
        &device,
        "replay-stale-1",
        &[PHONE],
        true,
        &[(PHONE, 1)],
    )
    .await;
    assert_eq!(
        stale.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{stale:?}"
    );
    let ack = whalerein_proto::RevocationAck::decode(stale.result_body.as_slice()).unwrap();
    assert_eq!(ack.replay_id, "replay-stale-1");
    assert!(!router.revocations_pending());
    assert!(
        hub.transport_peer(&DeviceId::parse(PHONE).unwrap())
            .unwrap()
            .is_some(),
        "the repaired Noise key survives a stale notice"
    );
    assert!(
        hub.store()
            .active_grant_for_device(&authority, PHONE)
            .expect("active grant")
            .is_some(),
        "the repaired grant survives a stale notice"
    );
    assert_eq!(
        hub.store()
            .installed_generation(&authority, PHONE)
            .expect("installed generation"),
        Some(2),
        "the stale notice cannot roll the installed generation back"
    );
    assert_eq!(
        hub.store()
            .revocation_generation(&authority, PHONE)
            .expect("revocation watermark"),
        Some(1),
        "the stale notice is still recorded as applied"
    );
    assert!(router.has_channel("channel-1"));
    assert_eq!(router.active_watch_ids(), vec![watch_id.clone()]);
    // The still-live channel keeps serving the repaired device.
    let check = query_host(
        &router,
        &mut device,
        "q-stale-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        check.error_code, 0,
        "the channel and watch must remain usable: {check:?}"
    );

    // The matching generation still revokes everything.
    let current = apply_revocation(
        &router,
        &device,
        "replay-current-2",
        &[PHONE],
        true,
        &[(PHONE, 2)],
    )
    .await;
    assert_eq!(
        current.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{current:?}"
    );
    assert_eq!(router.channel_count(), 0);
    assert!(router.active_watch_ids().is_empty());
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_none());
}

#[test]
fn a_final_replay_cannot_open_the_gate_while_an_earlier_notice_applies() {
    let gate = super::super::RevocationGate::default();
    let earlier = gate.enter();
    let final_ticket = gate.enter();

    // The final notice wins the apply lock while the earlier notice is still
    // in flight. Its success must not open the gate yet.
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, final_ticket, true, true);
    }
    assert!(
        !gate.leave(),
        "the final notice cannot open the gate while an earlier notice applies"
    );

    // Once the earlier notice also succeeds, the last notice may open it.
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, earlier, false, true);
    }
    assert!(
        gate.leave(),
        "the gate opens only after the last in-flight notice succeeds"
    );

    // A failed earlier notice keeps the gate closed for an authoritative
    // replay even after the final notice succeeded.
    let gate = super::super::RevocationGate::default();
    let earlier = gate.enter();
    let final_ticket = gate.enter();
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, final_ticket, true, true);
    }
    assert!(!gate.leave());
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, earlier, false, false);
    }
    assert!(
        !gate.leave(),
        "a failed notice in the batch keeps the gate closed"
    );
}

#[tokio::test]
async fn stale_final_revocation_leave_cannot_clear_newer_connection_fence() {
    let (_hub, router, _device) = fixture().await;
    let router = Arc::new(router);
    // Connection epoch 1 begins with revocations fenced.
    router.note_transport_connected();
    assert!(router.revocations_pending());

    let ticket = router.revocation_gate.enter();
    {
        let mut batch = router.revocation_gate.lock();
        router
            .revocation_gate
            .record(&mut batch, ticket, true, true);
    }

    // Interleaving 1: Task A calls leave() while the batch lock is held by a
    // concurrent reconnect (epoch 2). Once epoch 2 resets the gate under the
    // lock, Task A's leave() must see epoch 2 and leave revocations_pending
    // armed.
    let epoch2_started = Arc::new(std::sync::Barrier::new(2));
    let router_a = Arc::clone(&router);
    let epoch2_started_a = Arc::clone(&epoch2_started);
    let batch_guard = router.revocation_gate.lock();
    let task_a = std::thread::spawn(move || {
        epoch2_started_a.wait();
        router_a.revocation_gate.leave()
    });
    epoch2_started.wait();
    // Drop the test guard right after Task A enters leave() and let epoch 2
    // race with Task A; regardless of whether Task A or note_transport_connected
    // acquires the batch lock first, calling note_transport_connected() must
    // leave revocations_pending == true once both finish.
    drop(batch_guard);
    router.note_transport_connected();
    let _opened = task_a.join().expect("task A joined");
    assert!(
        router.revocations_pending(),
        "a stale epoch-1 final revocation must never clear epoch-2's revocations_pending fence"
    );

    // Interleaving 2: Repeated concurrent races between final revocation
    // leave() and note_transport_connected() / fence_connection() must never
    // leave the newer epoch unfenced.
    for _ in 0..64 {
        router.note_transport_connected();
        let ticket = router.revocation_gate.enter();
        {
            let mut batch = router.revocation_gate.lock();
            router
                .revocation_gate
                .record(&mut batch, ticket, true, true);
        }
        let go = Arc::new(std::sync::Barrier::new(2));
        let router_a = Arc::clone(&router);
        let go_a = Arc::clone(&go);
        let task_a = std::thread::spawn(move || {
            go_a.wait();
            router_a.revocation_gate.leave()
        });
        go.wait();
        router.note_transport_connected();
        let _ = task_a.join().expect("task A joined");
        assert!(
            router.revocations_pending(),
            "concurrent leave() + note_transport_connected() must keep epoch fenced"
        );
    }
}

#[tokio::test]
async fn expired_session_authorities_are_reaped() {
    let (_hub, router, device) = fixture().await;
    let now = crate::util::now_unix_ms();
    {
        let mut authorities = router
            .session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        authorities.insert(
            "expired-session".into(),
            scoped_authority("expired-session", PHONE, now - 1),
        );
        authorities.insert(
            "live-session".into(),
            scoped_authority("live-session", PHONE, now + 60_000),
        );
    }

    router.prune_expired();
    assert_eq!(
        router.session_authority_count(),
        1,
        "the expired authority is reaped and the live one is retained"
    );

    // A replacement WebSocket connection discards staged authorities.
    router.reset_connection();
    assert_eq!(router.session_authority_count(), 0);

    // Ending the Device session (revocation) also drops its staged authority.
    router
        .session_authorities
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(
            "device-session".into(),
            scoped_authority("device-session", PHONE, now + 60_000),
        );
    apply_revocation(&router, &device, "replay-end-session", &[PHONE], true, &[]).await;
    assert_eq!(router.session_authority_count(), 0);
}

#[tokio::test]
async fn a_reconnect_waits_for_the_final_revocation_replay() {
    let (_hub, router, mut device) = fixture().await;
    router.reset_connection();
    assert!(
        router.revocations_pending(),
        "a WebSocket connect fences new channels"
    );

    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let gated = router
        .handle(request("h-gate-1", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(gated.status, whalerein_proto::OnlineStatus::Rejected as i32);
    assert_eq!(
        gated.error_code,
        whalerein_proto::ErrorCode::RevocationsPending as i32
    );

    // A non-final replay applies its devices but leaves the gate closed.
    let partial = apply_revocation(&router, &device, "replay-partial", &[], false, &[]).await;
    assert_eq!(
        partial.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    assert!(router.revocations_pending());

    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let still_gated = router
        .handle(request("h-gate-2", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(
        still_gated.error_code,
        whalerein_proto::ErrorCode::RevocationsPending as i32
    );

    // Only the final authoritative replay opens the gate.
    replay_final_revocation(&router, &device).await;
    establish(&router, &mut device).await;
    assert_eq!(router.channel_count(), 1);
}

#[tokio::test]
async fn a_revoked_grant_command_is_forbidden_not_internal() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let authority = hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let grant = hub
        .store()
        .active_grant_for_device(&authority, PHONE)
        .expect("grant lookup")
        .expect("active grant");
    assert!(hub
        .revoke_grant(&grant.grant_id, "test revocation")
        .unwrap());

    let denied = query_host(
        &router,
        &mut device,
        "q-revoked-dispatch",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session,
                    text: "after revocation".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    images: Vec::new(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32,
        "a revoked grant is a scope denial, not an internal failure: {denied:?}"
    );
}
