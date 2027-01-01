//! Direct-path routing, trusted inbound binding and eviction (plan Step 1.5).
//!
//! The Access WebSocket relay stays the anchor: these tests pin that a
//! registered direct path owns best-effort `event`/`live` frames, that every
//! fallback keeps the exact relay semantics, that control-plane traffic never
//! uses a direct path, and that a direct inbound query is dispatched with
//! Hub-derived identity fields only.

use super::*;

use crate::transport::dispatcher::test_support::InMemoryDirectPath;
use crate::transport::dispatcher::DirectPeerBinding;
use crate::transport::router::Outbound;

/// One committed-event envelope; contents are irrelevant to routing.
fn envelope(device_id: &str, channel_id: &str) -> whalerein_proto::EventEnvelope {
    whalerein_proto::EventEnvelope {
        host_id: "host-1".into(),
        device_id: device_id.to_owned(),
        channel_id: channel_id.to_owned(),
        ..Default::default()
    }
}

fn event_outbound(device_id: &str, channel_id: &str) -> Outbound {
    Outbound::Event {
        device_id: device_id.to_owned(),
        envelope: envelope(device_id, channel_id),
    }
}

fn live_outbound(device_id: &str, channel_id: &str) -> Outbound {
    Outbound::Live {
        device_id: device_id.to_owned(),
        envelope: envelope(device_id, channel_id),
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        preview: None,
    }
}

fn register(router: &HostRouter, direct: &InMemoryDirectPath) {
    router
        .register_direct_path(direct.as_path())
        .expect("direct path registers");
}

/// Record a durable revocation generation directly in the store, which is what
/// `HostRouter::device_revoked` fences against.
fn record_revocation(hub: &Hub, generation: i64) {
    let authority = hub
        .authority()
        .expect("fixture authority")
        .authority
        .as_str()
        .to_string();
    let now = crate::util::now_unix_ms();
    hub.store()
        .record_revocation(&authority, PHONE, generation, "direct-test", now, now)
        .expect("revocation recorded");
}

#[tokio::test]
async fn direct_path_prefers_the_registered_path_for_events_and_live() {
    let (_hub, router, _device, mut control) = fixture_with_outbox().await;
    let mut direct = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    register(&router, &direct);
    let outbox = router.outbox().expect("outbox attached");

    assert!(outbox.send(event_outbound(PHONE, "chan-1")).unwrap());
    assert!(
        control.try_recv().is_err(),
        "an event accepted by the direct path never enters the Access control lane"
    );
    assert!(direct.events.try_recv().is_ok());
    assert!(direct.live.try_recv().is_err());

    assert!(outbox.send(live_outbound(PHONE, "chan-1")).unwrap());
    assert_eq!(
        outbox.live.len(),
        0,
        "a direct preview never enters the lane"
    );
    assert!(direct.live.try_recv().is_ok());
    assert!(control.try_recv().is_err());
    assert!(!direct.is_closed());
}

#[tokio::test]
async fn direct_path_event_failure_falls_back_to_the_access_control_lane() {
    let (_hub, router, _device, mut control) = fixture_with_outbox().await;
    let mut direct = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    direct.reject_events();
    register(&router, &direct);
    let outbox = router.outbox().expect("outbox attached");

    assert!(
        outbox.send(event_outbound(PHONE, "chan-1")).unwrap(),
        "the Access control lane accepts the event"
    );
    assert!(matches!(control.try_recv(), Ok(Outbound::Event { .. })));
    assert!(direct.events.try_recv().is_err());
    assert!(direct.is_closed(), "the failed path is evicted and closed");
    assert_eq!(router.dispatcher().path_count(), 0);
    assert_eq!(
        router.dispatcher().max_inline_bytes_for(PHONE, "chan-1"),
        None
    );
}

#[tokio::test]
async fn unusable_direct_path_falls_back_to_the_access_control_lane() {
    let (_hub, router, _device, mut control) = fixture_with_outbox().await;
    let direct = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    direct.become_unusable();
    register(&router, &direct);
    let outbox = router.outbox().expect("outbox attached");

    assert!(outbox.send(event_outbound(PHONE, "chan-1")).unwrap());
    assert!(matches!(control.try_recv(), Ok(Outbound::Event { .. })));
    assert!(
        direct.is_closed(),
        "an unusable path is evicted on first sight"
    );
    assert_eq!(router.dispatcher().path_count(), 0);
}

#[tokio::test]
async fn direct_path_live_failure_falls_back_to_the_access_live_lane() {
    let (_hub, router, _device, mut control) = fixture_with_outbox().await;
    let direct = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    direct.reject_live();
    register(&router, &direct);
    let outbox = router.outbox().expect("outbox attached");

    assert!(outbox.send(live_outbound(PHONE, "chan-1")).unwrap());
    assert_eq!(
        outbox.live.len(),
        1,
        "a failed direct preview falls back to the Access live lane"
    );
    assert!(
        control.try_recv().is_err(),
        "previews never enter the control lane"
    );
    assert!(direct.is_closed());
    assert_eq!(router.dispatcher().path_count(), 0);
}

#[tokio::test]
async fn session_alerts_always_use_the_access_control_lane() {
    let (_hub, router, _device, mut control) = fixture_with_outbox().await;
    let mut direct = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    register(&router, &direct);
    let outbox = router.outbox().expect("outbox attached");

    assert!(outbox
        .send(Outbound::SessionAlert {
            signal: Default::default(),
        })
        .unwrap());
    assert!(matches!(
        control.try_recv(),
        Ok(Outbound::SessionAlert { .. })
    ));
    assert!(direct.events.try_recv().is_err());
    assert!(direct.live.try_recv().is_err());
    assert!(
        !direct.is_closed(),
        "control traffic never touches a direct path"
    );
}

#[tokio::test]
async fn mixed_direct_and_relay_channels_for_one_device_never_cross_talk() {
    let (_hub, router, _device, mut control) = fixture_with_outbox().await;
    let mut first = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    let mut second = InMemoryDirectPath::new(PHONE, "chan-2", "conn-2", 4096);
    register(&router, &first);
    register(&router, &second);
    let outbox = router.outbox().expect("outbox attached");

    // Each direct channel receives only its own envelopes.
    assert!(outbox.send(event_outbound(PHONE, "chan-1")).unwrap());
    assert!(outbox.send(live_outbound(PHONE, "chan-2")).unwrap());
    assert_eq!(
        first
            .events
            .try_recv()
            .expect("chan-1 direct event")
            .channel_id,
        "chan-1"
    );
    assert!(first.live.try_recv().is_err());
    assert_eq!(
        second
            .live
            .try_recv()
            .expect("chan-2 direct live")
            .channel_id,
        "chan-2"
    );
    assert!(second.events.try_recv().is_err());
    assert!(control.try_recv().is_err());

    // A relay-only sibling channel of the same Device must stay on the relay
    // even when only one direct path is registered for that Device.
    router.dispatcher().evict_connection(PHONE, "conn-2");
    assert_eq!(router.dispatcher().path_count(), 1);
    assert!(outbox
        .send(event_outbound(PHONE, "chan-relay-only"))
        .unwrap());
    match control.try_recv() {
        Ok(Outbound::Event { envelope, .. }) => assert_eq!(envelope.channel_id, "chan-relay-only"),
        _ => panic!("expected relay-only channel event on relay control lane"),
    }
    assert!(
        first.events.try_recv().is_err(),
        "a relay-only channel must never cross-talk onto another channel's direct path"
    );
    assert!(!first.is_closed());
}

#[tokio::test]
async fn direct_inbound_query_is_dispatched_with_the_hub_binding() {
    let (hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    // A revocation at generation 5 rejects the peer-reported generation 0, so
    // success proves the Hub overwrote it with the trusted generation 10.
    record_revocation(&hub, 5);
    let binding = DirectPeerBinding {
        device_id: PHONE.into(),
        channel_id: device.channel_id.clone(),
        connection_ref: "anchor-conn".into(),
        grant_generation: 10,
        enrollment_generation: 7,
        device_session_id: "".into(),
        proof_expected: false,
    };
    let direct =
        InMemoryDirectPath::with_generations(PHONE, &device.channel_id, "anchor-conn", 10, 7, 4096);
    register(&router, &direct);

    let expires_at_unix_ms = crate::util::now_unix_ms() + 30_000;
    let request_id = "q-direct";
    let aad = aad(&device, request_id, expires_at_unix_ms);
    let frame = device.seal(
        &aad,
        &RequestPayload {
            payload: Some(request_payload::Payload::Ping(Ping {
                client_time_unix_ms: 1,
            })),
        },
    );
    let mut incoming = request(
        request_id,
        RequestKind::Query,
        &device,
        frame.encode_to_vec(),
    );
    incoming.expires_at_unix_ms = expires_at_unix_ms;
    // The direct peer lies about every Hub-derived routing field.
    incoming.device_id = "evil-device".into();
    incoming.channel_id = "evil-channel".into();
    incoming.connection_ref = "peer-conn".into();
    incoming.grant_generation = 0;
    incoming.enrollment_generation = 999;
    // The peer also forges the managed-session/proof fields; the standalone
    // Hub binding must clear both.
    incoming.device_session_id = "evil-session".into();
    incoming.proof_expected = true;

    let result = router
        .handle_direct_request(&binding, incoming)
        .await
        .expect("a direct query is answered");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    assert_eq!(
        result.device_id, PHONE,
        "the reply is bound to the trusted id"
    );
    assert_eq!(result.request_id, request_id);
    let sealed = EncryptedFrame::decode(result.result_body.as_slice()).unwrap();
    let response = device.open(&sealed, &aad);
    assert!(matches!(
        response.payload,
        Some(response_payload::Payload::Pong(_))
    ));
}

#[tokio::test]
async fn direct_inbound_rejects_non_query_kinds_before_router_dispatch() {
    let (_hub, router, device) = fixture().await;
    let binding = DirectPeerBinding {
        device_id: PHONE.into(),
        channel_id: "chan-1".into(),
        connection_ref: "anchor-conn".into(),
        grant_generation: 0,
        enrollment_generation: 0,
        device_session_id: "".into(),
        proof_expected: false,
    };
    for kind in [
        RequestKind::Handshake,
        RequestKind::Command,
        RequestKind::SelfStatus,
    ] {
        // The request id is invalid, so reaching `HostRouter::handle` would
        // return `None` instead of an observable rejection.
        let incoming = request("bad|id", kind, &device, Vec::new());
        let result = router
            .handle_direct_request(&binding, incoming)
            .await
            .expect("the direct adapter rejects synchronously");
        assert_eq!(
            result.status,
            whalerein_proto::OnlineStatus::Rejected as i32,
            "{kind:?}"
        );
        assert_eq!(
            result.error_code,
            whalerein_proto::ErrorCode::Forbidden as i32
        );
        assert_eq!(
            result.error_message,
            "direct path accepts only query requests"
        );
    }
}

#[tokio::test]
async fn direct_inbound_rejects_a_revoked_grant_generation() {
    let (hub, router, device) = fixture().await;
    record_revocation(&hub, 5);
    let binding = DirectPeerBinding {
        device_id: PHONE.into(),
        channel_id: "chan-revoked".into(),
        connection_ref: "conn-revoked".into(),
        grant_generation: 5,
        enrollment_generation: 0,
        device_session_id: "".into(),
        proof_expected: false,
    };
    let direct = InMemoryDirectPath::new(PHONE, "chan-revoked", "conn-revoked", 4096);
    assert!(
        router.register_direct_path(direct.as_path()).is_err(),
        "a revoked grant generation cannot register a direct path"
    );
    let incoming = request("q-revoked", RequestKind::Query, &device, Vec::new());
    let result = router
        .handle_direct_request(&binding, incoming)
        .await
        .expect("the revoked query is rejected");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    assert_eq!(result.error_message, "direct path grant is revoked");
}

#[tokio::test]
async fn disconnect_device_evicts_every_direct_path_for_the_device() {
    let (_hub, router, _device) = fixture().await;
    let first = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    let second = InMemoryDirectPath::new(PHONE, "chan-2", "conn-2", 4096);
    let other = InMemoryDirectPath::new("tablet", "chan-3", "conn-3", 4096);
    register(&router, &first);
    register(&router, &second);
    register(&router, &other);

    router.disconnect_device(PHONE);

    assert!(first.is_closed(), "every channel of the Device is closed");
    assert!(second.is_closed());
    assert!(!other.is_closed(), "another Device keeps its path");
    assert_eq!(router.dispatcher().path_count(), 1);
}

#[tokio::test]
async fn release_device_evicts_the_device_direct_path() {
    let (_hub, router, _device) = fixture().await;
    let direct = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    register(&router, &direct);

    router.release_device(PHONE);

    assert!(
        direct.is_closed(),
        "an offline Device loses its direct path"
    );
    assert_eq!(router.dispatcher().path_count(), 0);
}

#[tokio::test]
async fn revocation_replay_evicts_the_device_direct_path() {
    let (_hub, router, device) = fixture().await;
    let direct = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    register(&router, &direct);

    let result = apply_revocation(
        &router,
        &device,
        "rev-direct",
        &[PHONE],
        true,
        &[(PHONE, 0)],
    )
    .await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    assert!(direct.is_closed(), "a revoked Device loses its direct path");
    assert_eq!(router.dispatcher().path_count(), 0);
}

#[tokio::test]
async fn transport_loss_evicts_all_direct_paths() {
    let (_hub, router, _device) = fixture().await;
    let first = InMemoryDirectPath::new(PHONE, "chan-1", "conn-1", 4096);
    let second = InMemoryDirectPath::new("tablet", "chan-2", "conn-2", 4096);
    register(&router, &first);
    register(&router, &second);

    // `note_cloud_lost` detaches the Access outbox, which is the anchor
    // generation boundary for every registered direct path.
    router.note_cloud_lost();

    assert!(first.is_closed(), "detach_outbox evicts every direct path");
    assert!(second.is_closed());
    assert_eq!(router.dispatcher().path_count(), 0);
}

#[tokio::test]
async fn an_invalid_binding_device_id_cannot_register_or_dispatch() {
    let (_hub, router, device) = fixture().await;
    let direct = InMemoryDirectPath::new("bad|device", "chan-1", "conn-1", 4096);
    assert!(
        router.register_direct_path(direct.as_path()).is_err(),
        "an unroutable Device id is rejected before it reaches the table"
    );
    let binding = DirectPeerBinding {
        device_id: "bad|device".into(),
        channel_id: "chan-1".into(),
        connection_ref: "conn-1".into(),
        grant_generation: 0,
        enrollment_generation: 0,
        device_session_id: "".into(),
        proof_expected: false,
    };
    let incoming = request("q-invalid", RequestKind::Query, &device, Vec::new());
    let result = router
        .handle_direct_request(&binding, incoming)
        .await
        .expect("the invalid binding is rejected");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
}

/// Seal one Ping query as the Device, without any forged routing/session fields.
fn direct_ping_request(device: &mut Device, id: &str) -> HostRequest {
    let expires_at_unix_ms = crate::util::now_unix_ms() + 30_000;
    let aad_bytes = aad(device, id, expires_at_unix_ms);
    let frame = device.seal(
        &aad_bytes,
        &RequestPayload {
            payload: Some(request_payload::Payload::Ping(Ping {
                client_time_unix_ms: 1,
            })),
        },
    );
    let mut incoming = request(id, RequestKind::Query, device, frame.encode_to_vec());
    incoming.expires_at_unix_ms = expires_at_unix_ms;
    incoming
}

/// BUG-092/SEC-1 same-class: a direct peer must not be able to downgrade the
/// trusted App-session proof policy or redirect the session id. The binding
/// says proof-bound `session-1`; the peer supplies `forged-session` and
/// `proof_expected=false`. Even if a valid authority exists for the forged
/// session, the request stays Unauthorized until the exact trusted session's
/// authority is staged; then the same forged request succeeds through the gate.
#[tokio::test]
async fn direct_inbound_proof_bound_binding_overrides_forged_peer_session_and_proof() {
    use ed25519_dalek::SigningKey;

    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let route = authority_fixture_route();
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    router.set_authority_public_key(signing.verifying_key().to_bytes());
    router.set_cloud_route(route.clone());
    let now = crate::util::now_unix_ms();

    // Stage a permit only for the session the peer claims. Trusting the peer's
    // session id would let proof_expected=false bypass the gate entirely, or
    // let a proof=true request match this authority. The Hub binding wins, so
    // the request must remain Unauthorized.
    let forged_permit = signed_authority_parts(
        &route,
        &signing,
        "ws-1",
        "forged-session",
        "authority-forged",
        PHONE,
        [3u8; 32],
        now,
        now + 30_000,
    );
    let staged = router
        .handle(request(
            "authority-forged",
            RequestKind::Authority,
            &device,
            forged_permit.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        staged.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{staged:?}"
    );

    let binding = DirectPeerBinding {
        device_id: PHONE.into(),
        channel_id: device.channel_id.clone(),
        connection_ref: "anchor-conn".into(),
        grant_generation: 10,
        enrollment_generation: 7,
        device_session_id: "session-1".into(),
        proof_expected: true,
    };
    let direct = InMemoryDirectPath::with_binding(
        PHONE,
        &device.channel_id,
        "anchor-conn",
        10,
        7,
        "session-1",
        true,
        4096,
    );
    register(&router, &direct);

    let mut incoming = direct_ping_request(&mut device, "q-direct-proof-forged");
    incoming.device_session_id = "forged-session".into();
    incoming.proof_expected = false;
    let rejected = router
        .handle_direct_request(&binding, incoming)
        .await
        .expect("a proof-bound direct query gets a typed rejection");
    assert_eq!(
        rejected.status,
        whalerein_proto::OnlineStatus::Rejected as i32,
        "peer-forged session/proof cannot match the staged forged-session permit: {rejected:?}"
    );
    assert_eq!(
        rejected.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32,
        "{rejected:?}"
    );
    assert_eq!(rejected.error_message, "session authority required");

    // Stage the exact-scope permit for the trusted binding session. The peer
    // still sends the same forged values; the binding wins and the gate admits.
    let exact_permit = signed_authority_parts(
        &route,
        &signing,
        "ws-1",
        "session-1",
        "authority-exact",
        PHONE,
        [3u8; 32],
        now,
        now + 30_000,
    );
    let staged = router
        .handle(request(
            "authority-exact",
            RequestKind::Authority,
            &device,
            exact_permit.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        staged.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{staged:?}"
    );
    let mut allowed = direct_ping_request(&mut device, "q-direct-proof-allowed");
    allowed.device_session_id = "forged-session".into();
    allowed.proof_expected = false;
    let result = router
        .handle_direct_request(&binding, allowed)
        .await
        .expect("an authorized direct query is answered");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    assert_eq!(result.error_code, 0);
}

/// Standalone (`""`/false) and legacy proof-less managed (`<session>`/false)
/// bindings must clear a peer's forged `proof_expected=true` and session id so
/// the Host does not require a Cloud authority on those legitimate paths.
#[tokio::test]
async fn direct_inbound_standalone_and_legacy_bindings_clear_forged_peer_proof_policy() {
    for (label, binding_session) in [("standalone", ""), ("legacy", "legacy-session")] {
        let (_hub, router, mut device) = fixture().await;
        establish(&router, &mut device).await;
        let binding = DirectPeerBinding {
            device_id: PHONE.into(),
            channel_id: device.channel_id.clone(),
            connection_ref: "anchor-conn".into(),
            grant_generation: 10,
            enrollment_generation: 7,
            device_session_id: binding_session.into(),
            proof_expected: false,
        };
        let direct = InMemoryDirectPath::with_binding(
            PHONE,
            &device.channel_id,
            "anchor-conn",
            10,
            7,
            binding_session,
            false,
            4096,
        );
        register(&router, &direct);
        let mut incoming = direct_ping_request(&mut device, &format!("q-{label}-forged"));
        incoming.device_session_id = "forged-session".into();
        incoming.proof_expected = true;
        let result = router
            .handle_direct_request(&binding, incoming)
            .await
            .expect("a standalone/legacy direct query is answered");
        assert_eq!(
            result.status,
            whalerein_proto::OnlineStatus::Succeeded as i32,
            "{label} binding must clear forged proof_expected/session without an authority: {result:?}"
        );
        assert_eq!(result.error_code, 0);
    }
}

/// Fail closed: a proof-bound binding that cannot name its managed session is
/// rejected at registration and can never dispatch, even when the peer supplies
/// a non-empty session id and proof flag of its own.
#[tokio::test]
async fn direct_inbound_proof_bound_binding_without_session_cannot_dispatch() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let binding = DirectPeerBinding {
        device_id: PHONE.into(),
        channel_id: device.channel_id.clone(),
        connection_ref: "anchor-conn".into(),
        grant_generation: 10,
        enrollment_generation: 7,
        device_session_id: "".into(),
        proof_expected: true,
    };
    let direct = InMemoryDirectPath::with_binding(
        PHONE,
        &device.channel_id,
        "anchor-conn",
        10,
        7,
        "",
        true,
        4096,
    );
    assert!(
        router.register_direct_path(direct.as_path()).is_err(),
        "a proof-bound direct path must name its managed App session at registration"
    );
    for (id, peer_proof, peer_session) in [
        ("q-direct-unnamed-proof-false", false, "forged-session"),
        ("q-direct-unnamed-proof-true", true, "forged-session"),
    ] {
        let mut incoming = direct_ping_request(&mut device, id);
        incoming.device_session_id = peer_session.into();
        incoming.proof_expected = peer_proof;
        let result = router
            .handle_direct_request(&binding, incoming)
            .await
            .expect("an unsatisfiable proof policy is rejected, never dispatched");
        assert_eq!(
            result.status,
            whalerein_proto::OnlineStatus::Rejected as i32,
            "peer session/proof {peer_session}/{peer_proof} must not satisfy an unnamed binding: {result:?}"
        );
        assert_eq!(
            result.error_code,
            whalerein_proto::ErrorCode::Unauthorized as i32,
            "{result:?}"
        );
        assert_eq!(result.error_message, "session authority required");
    }
}
