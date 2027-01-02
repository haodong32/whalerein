//! Session watches, channel ownership and watch generations.

use super::*;

/// Pop the next preview from the dedicated live lane, waiting for the watch
/// task to enqueue it.
async fn next_live_outbound(live: &super::super::LiveLane) -> super::super::Outbound {
    loop {
        if let Some(outbound) = live.pop() {
            return outbound;
        }
        live.wait_for_item().await;
    }
}

async fn next_published_event(
    published: &mut tokio::sync::mpsc::Receiver<super::super::Outbound>,
) -> whalerein_proto::EventEnvelope {
    take_envelope(
        tokio::time::timeout(Duration::from_secs(2), published.recv())
            .await
            .expect("watch task must publish an outbound event")
            .unwrap(),
    )
}

/// A source's definite watch-start rejection must reach the device with its
/// wire class instead of collapsing into an internal/uncertain failure. Core
/// ends a watch on not_found/unsupported/unauthorized/forbidden/
/// payload_too_large/invalid_argument/protocol_version_incompatible and keeps
/// conflict/expired/internal retryable, so the class is what the client acts on.
#[test]
fn watch_start_adapter_rejections_keep_their_wire_class() {
    use crate::adapter::AdapterError;
    use crate::error::HubError;
    use crate::types::RejectCode;

    for (error, code, detail) in [
        (
            AdapterError::Rejected(RejectCode::NotFound),
            ErrorCode::NotFound,
            "session not found",
        ),
        (
            AdapterError::Rejected(RejectCode::StaleTarget),
            ErrorCode::Conflict,
            "stale target",
        ),
        (
            AdapterError::Rejected(RejectCode::Conflict),
            ErrorCode::Conflict,
            "busy",
        ),
        (
            AdapterError::Rejected(RejectCode::Busy),
            ErrorCode::Conflict,
            "busy",
        ),
        (
            AdapterError::Rejected(RejectCode::Expired),
            ErrorCode::Expired,
            "expired",
        ),
        (
            AdapterError::Rejected(RejectCode::Unsupported),
            ErrorCode::UnsupportedCapability,
            "unsupported",
        ),
        (
            AdapterError::Unsupported,
            ErrorCode::UnsupportedCapability,
            "unsupported",
        ),
        (
            AdapterError::Unauthorized,
            ErrorCode::Unauthorized,
            "source authorization failed",
        ),
        (
            AdapterError::Rejected(RejectCode::ScopeDenied),
            ErrorCode::Forbidden,
            "scope denied",
        ),
        (
            AdapterError::Rejected(RejectCode::PayloadTooLarge),
            ErrorCode::PayloadTooLarge,
            "source response exceeds the transport budget",
        ),
        (
            AdapterError::ResponseTooLarge,
            ErrorCode::PayloadTooLarge,
            "source response exceeds the transport budget",
        ),
        (
            AdapterError::Rejected(RejectCode::InvalidRequest),
            ErrorCode::InvalidArgument,
            "invalid_request",
        ),
        (
            AdapterError::Rejected(RejectCode::ProtocolMismatch),
            ErrorCode::ProtocolVersionIncompatible,
            "protocol version incompatible",
        ),
        (
            AdapterError::Transport("socket closed".into()),
            ErrorCode::Unavailable,
            "Agent unavailable",
        ),
    ] {
        let mapped = crate::router::watch_start_error(error);
        assert_eq!(
            hub_error(mapped),
            (code, detail.to_string()),
            "watch start class"
        );
    }
    // Unclassified or infrastructure failures stay internal and retryable.
    for error in [
        AdapterError::Protocol("bad frame".into()),
        AdapterError::Internal("boom".into()),
        AdapterError::AttachmentRejected("attachment".into()),
        AdapterError::CreateWorkspaceNotFound,
        AdapterError::CreatePresetNotFound,
        AdapterError::Rejected(RejectCode::Internal),
    ] {
        let mapped = crate::router::watch_start_error(error);
        assert!(
            matches!(mapped, HubError::Adapter(_)),
            "expected Adapter, got {mapped:?}"
        );
        assert_eq!(hub_error(mapped).0, ErrorCode::Internal);
    }
}

async fn version_check(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
    session: &str,
) -> whalerein_proto::VersionCheck {
    let response = query(
        router,
        device,
        id,
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session.to_string(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::VersionChecks(versions) = response.payload.unwrap() else {
        panic!("version checks");
    };
    versions
        .checks
        .into_iter()
        .next()
        .expect("one version check")
}

async fn wait_watch_revision(router: &HostRouter, watch_id: &str, expected: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while router
        .channel_registry
        .watch_state_snapshot(watch_id)
        .map(|(revision, _)| revision)
        != Some(expected)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "watch state revision did not reach {expected}"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn watch_returns_a_baseline_and_unwatch_clears_it() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-w-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let ready = query(
        &router,
        &mut device,
        "q-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.clone(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::WatchReady(ready) = ready.payload.unwrap() else {
        panic!("watch ready");
    };
    assert!(!ready.watch_id.is_empty());
    let state = ready.state.unwrap();
    assert_eq!(state.session.as_ref().unwrap().session_id, session);
    assert!(!state.live_epoch.is_empty());
    assert_eq!(state.projection_id, "whalerein/hub/v1");

    let unwatch = query(
        &router,
        &mut device,
        "q-unwatch",
        RequestPayload {
            payload: Some(request_payload::Payload::UnwatchSession(
                whalerein_proto::UnwatchSession {
                    watch_id: ready.watch_id,
                },
            )),
        },
    )
    .await;
    assert!(unwatch.payload.is_none());
    assert!(
        router.active_watch_ids().is_empty(),
        "an explicit unwatch releases its watch"
    );
}

#[tokio::test]
async fn a_channel_close_releases_its_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-cc-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id.clone()]);

    // A fresh process may connect on a new channel while the old channel owns
    // a live watch. Closing that old channel is the only path that releases
    // the watch; the sibling handshake must not supersede it.
    reconnect(&router, &mut device, "channel-2").await;
    assert_eq!(
        router.active_watch_ids(),
        vec![watch_id.clone()],
        "a sibling channel must not close a live watch"
    );
    router.close_channel_for_test("channel-1");
    assert!(
        router.active_watch_ids().is_empty(),
        "closing the owning channel must release its watch"
    );
    let check = query_host(
        &router,
        &mut device,
        "q-cc-check",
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
        check.error_code,
        whalerein_proto::ErrorCode::Expired as i32,
        "a missing observation on a visible session requires reattachment"
    );

    // No Hub restart: the reconnected channel can open a replacement watch.
    let replacement = open_watch(&router, &mut device, "q-cc-replace", &session).await;
    assert_eq!(router.active_watch_ids(), vec![replacement]);
}

#[tokio::test]
async fn a_channel_expiry_releases_its_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-ce-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id]);

    // A disconnected Device never sends another request, so expiry (not a
    // later handshake) must be the path that releases its watch.
    router.expire_channel_for_test("channel-1");
    router.prune_expired();
    assert_eq!(router.channel_count(), 0);
    assert!(
        router.active_watch_ids().is_empty(),
        "channel expiry must release its watch"
    );
}

#[tokio::test]
async fn a_sibling_send_does_not_close_a_live_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-ss-watch", &session).await;

    // A second connection for the same Device may carry ordinary queries, but
    // it must not reclaim the channel that owns the observation.
    reconnect(&router, &mut device, "channel-2").await;
    assert_eq!(router.channel_count(), 2);
    assert!(router.has_channel("channel-1"));
    assert!(router.has_channel("channel-2"));

    query(
        &router,
        &mut device,
        "q-ss-ping",
        RequestPayload {
            payload: Some(request_payload::Payload::Ping(Ping {
                client_time_unix_ms: 1,
            })),
        },
    )
    .await;

    assert_eq!(
        router.active_watch_ids(),
        vec![watch_id],
        "a send on a sibling channel must not kill the watch"
    );
}

#[tokio::test]
async fn an_idle_sibling_channel_is_reclaimed() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;

    reconnect(&router, &mut device, "channel-2").await;

    assert_eq!(router.channel_count(), 1);
    assert!(!router.has_channel("channel-1"));
    assert!(router.has_channel("channel-2"));
}

#[tokio::test]
async fn closing_a_channel_releases_its_watch_permit() {
    let (hub, router, mut device) = fixture_with_limits(crate::IsolationConfig {
        max_watches_per_instance: 1,
        ..Default::default()
    })
    .await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-pr-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id]);

    router.close_channel_for_test("channel-1");
    for _ in 0..100 {
        if router.active_watch_ids().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        router.active_watch_ids().is_empty(),
        "closing the owner removes its watch"
    );

    // The only watch permit must be available again without a Hub restart.
    reconnect(&router, &mut device, "channel-2").await;
    let replacement = open_watch(&router, &mut device, "q-pr-replace", &session).await;
    assert_eq!(router.active_watch_ids(), vec![replacement]);
}

#[tokio::test]
async fn a_ws_reconnect_drops_channels_and_watches() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-br-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id]);

    // The WebSocket loop calls this before every replacement WebSocket connection.
    router.reset_connection();
    assert_eq!(router.channel_count(), 0);
    assert!(
        router.active_watch_ids().is_empty(),
        "a WebSocket reconnect must not revive an old watch"
    );
    let stale = query_host(
        &router,
        &mut device,
        "q-br-stale",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        stale.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn a_replacement_watch_supersedes_the_previous_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let first = open_watch(&router, &mut device, "q-rw-first", &session).await;
    let second = open_watch(&router, &mut device, "q-rw-second", &session).await;
    assert_ne!(first, second);
    assert_eq!(
        router.active_watch_ids(),
        vec![second.clone()],
        "a new watch for the Device session replaces the superseded watch"
    );

    // The superseded id is inert: unwatching it cannot remove the live watch.
    close_watch(&router, &mut device, "q-rw-stale", &first).await;
    assert_eq!(router.active_watch_ids(), vec![second.clone()]);

    let check = query(
        &router,
        &mut device,
        "q-rw-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session,
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::VersionChecks(versions) = check.payload.unwrap() else {
        panic!("version checks");
    };
    assert_eq!(versions.checks[0].watch_id, second);
}

#[tokio::test]
async fn receive_advertisements_use_fresh_monotonic_generations() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let first = device
        .ready
        .as_ref()
        .and_then(|ready| ready.receive.as_ref())
        .map(|receive| receive.connection_generation)
        .expect("channel ready carries a receive advertisement");
    assert!(first > 1, "a receive generation is never the literal 1");

    reconnect(&router, &mut device, "channel-2").await;
    let second = device
        .ready
        .as_ref()
        .and_then(|ready| ready.receive.as_ref())
        .map(|receive| receive.connection_generation)
        .expect("channel ready carries a receive advertisement");
    assert!(
        second > first,
        "a reconnect must advertise a fresh monotonic generation"
    );
}

#[tokio::test]
async fn a_superseded_watch_cannot_keep_a_permit() {
    let (hub, router, mut device) = fixture_with_limits(crate::IsolationConfig {
        max_watches_per_instance: 1,
        ..Default::default()
    })
    .await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let first = open_watch(&router, &mut device, "q-permit-first", &session).await;
    let second = open_watch(&router, &mut device, "q-permit-second", &session).await;
    assert_ne!(first, second);
    assert_eq!(router.active_watch_ids(), vec![second]);
}

#[tokio::test]
async fn a_cross_channel_watch_replacement_returns_the_old_channel_to_idle() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first = open_watch(&router, &mut device, "q-xch-first", &session).await;

    // A live watch keeps its sibling channel alive across a reconnect.
    reconnect(&router, &mut device, "channel-2").await;
    assert!(router.has_channel("channel-1"));
    assert_eq!(
        router.channel_state_for_test("channel-1"),
        Some(crate::runtime::channel::ChannelState::Watching)
    );

    // Moving the watch to the replacement channel supersedes the old entry;
    // the old channel must become idle and therefore reclaimable.
    let second = open_watch(&router, &mut device, "q-xch-second", &session).await;
    assert_ne!(first, second);
    assert_eq!(
        router.channel_state_for_test("channel-1"),
        Some(crate::runtime::channel::ChannelState::Idle)
    );
    assert_eq!(
        router.channel_state_for_test("channel-2"),
        Some(crate::runtime::channel::ChannelState::Watching)
    );

    // A later handshake reclaims the now-idle old channel, while the channel
    // that still owns the watch survives.
    reconnect(&router, &mut device, "channel-3").await;
    assert!(!router.has_channel("channel-1"));
    assert!(router.has_channel("channel-2"));
    assert_eq!(
        router.channel_state_for_test("channel-2"),
        Some(crate::runtime::channel::ChannelState::Watching)
    );
}

#[tokio::test]
async fn watch_replacements_are_reported_and_counted() {
    use crate::observe::metrics::HubMetrics;

    let (hub, router, mut device) = fixture().await;
    let metrics = Arc::new(HubMetrics::new());
    router.set_hub_metrics(Arc::clone(&metrics));
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let first = open_watch(&router, &mut device, "q-count-first", &session).await;
    let second = open_watch(&router, &mut device, "q-count-second", &session).await;
    assert_ne!(first, second);

    let (_, watches) = router.channel_summaries();
    assert_eq!(watches.len(), 1);
    assert_eq!(watches[0].id, second);
    assert_eq!(watches[0].replacements, 1);
    assert!(
        metrics
            .render_prometheus()
            .contains("whalerein_hub_watch_replacements_total 1"),
        "one superseded watch is counted once:\n{}",
        metrics.render_prometheus()
    );
}

#[tokio::test]
async fn check_versions_accepts_an_uppercase_session_id() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch = open_watch(&router, &mut device, "q-upper-watch", &session).await;

    let upper = session.to_ascii_uppercase();
    let response = query(
        &router,
        &mut device,
        "q-upper-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions { session_id: upper },
            )),
        },
    )
    .await;
    let response_payload::Payload::VersionChecks(checks) = response.payload.unwrap() else {
        panic!("version checks");
    };
    assert_eq!(checks.checks[0].watch_id, watch);
}

#[tokio::test]
async fn watch_events_are_sealed_for_the_device_channel() {
    use chacha20poly1305::aead::{Aead, Payload as AeadPayload};
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};

    let (hub, _router, _device) = fixture().await;
    let channel = Arc::new(crate::transport::crypto::SecureChannel::new(
        "channel-1",
        ChannelKeys::from_split(([1u8; 32], [2u8; 32])),
    ));
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let key = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: session.as_str().to_string(),
    };
    // The watch task only runs for an installed watch: register the channel and
    // watch in the same registry the task reports into, so the run-phase state
    // arm has an authoritative snapshot to advance.
    let registry = Arc::new(crate::runtime::channel::ChannelRegistry::new());
    let now = crate::util::now_unix_ms();
    registry
        .install(
            crate::runtime::channel::ChannelInstall {
                channel_id: "channel-1".into(),
                device: PHONE.into(),
                grant_id: "grant-1".into(),
                secure: Arc::clone(&channel),
                catalog_changed_events: false,
            },
            now,
        )
        .unwrap();
    let (cancel, cancel_rx) = tokio::sync::oneshot::channel();
    registry
        .install_watch(
            "watch-1".into(),
            "channel-1",
            PHONE,
            session.as_str(),
            now,
            whalerein_proto::RunPhase::Idle as i32,
            cancel,
        )
        .unwrap();
    let (sender, mut published) = tokio::sync::mpsc::channel(512);
    let live_lane = Arc::new(super::super::LiveLane::new(
        super::super::LIVE_OUTBOUND_CAPACITY,
    ));
    let (events, receiver) = tokio::sync::mpsc::channel(4);
    tokio::spawn(super::super::run_watch(
        receiver,
        cancel_rx,
        super::super::WatchContext {
            #[cfg(feature = "test-support")]
            fixture_watch_drops: Arc::default(),
            hub,
            device: crate::DeviceId::parse(PHONE).unwrap(),
            registry,
            outbox: super::super::Outbox {
                sender,
                live: Arc::clone(&live_lane),
                overflow: Arc::new(super::super::OverflowSignal::new()),
                direct: None,
            },
            channel: Arc::clone(&channel),
            host_id: "host-1".into(),
            device_id: PHONE.into(),
            watch_id: "watch-1".into(),
            session: key.clone(),
            public_session: session.clone(),
            identity: HostIdentity::generate(),
            authority: "authority".into(),
            instance: "instance".into(),
            session_authorities: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        },
    ));
    events
        .send(crate::RoutedEvent::HistoryBatch {
            session: session.clone(),
            from: None,
            messages: vec![crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m1".into(),
                delivery_id: None,
                role: "assistant".into(),
                text: "streamed".into(),
                blocks: Vec::new(),
            }],
            cursor: crate::HistoryCursor("cursor-1".into()),
        })
        .await
        .unwrap();

    let envelope = take_envelope(
        tokio::time::timeout(std::time::Duration::from_secs(2), published.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
        host_id: "host-1",
        device_id: PHONE,
        channel_id: "channel-1",
        created_at_unix_ms: envelope.created_at_unix_ms,
    });
    let cipher = ChaCha20Poly1305::new_from_slice(&[2u8; 32]).unwrap();
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&envelope.nonce),
            AeadPayload {
                msg: &envelope.ciphertext,
                aad: &aad,
            },
        )
        .unwrap();
    let payload = whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap();
    let update = payload.update.unwrap();
    assert_eq!(update.watch_id, "watch-1");
    assert_eq!(update.session.as_ref().unwrap(), &key);
    let whalerein_proto::session_update::Payload::History(batch) = update.payload.unwrap() else {
        panic!("history update");
    };
    assert_eq!(batch.to_cursor, "cursor-1");
    assert_eq!(batch.projection_id, "whalerein/hub/v1");
    let message = batch.changes[0].message.as_ref().unwrap();
    assert_eq!(message.role, whalerein_proto::MessageRole::Assistant as i32);
    assert_eq!(message.blocks[0].block_id, "text-0");
    assert!(matches!(
        message.blocks[0].content,
        Some(whalerein_proto::content_block::Content::Text(_))
    ));

    let decrypt = |envelope: &whalerein_proto::EventEnvelope| {
        let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
            host_id: "host-1",
            device_id: PHONE,
            channel_id: "channel-1",
            created_at_unix_ms: envelope.created_at_unix_ms,
        });
        let cipher = ChaCha20Poly1305::new_from_slice(&[2u8; 32]).unwrap();
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&envelope.nonce),
                AeadPayload {
                    msg: &envelope.ciphertext,
                    aad: &aad,
                },
            )
            .unwrap();
        whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap()
    };

    let live = [
        crate::LiveUpdate::Started { turn: 1, step: 1 },
        crate::LiveUpdate::Delta {
            block_id: "reasoning-0".into(),
            kind: crate::LiveBlockKind::Reasoning,
            text: "think".into(),
        },
        crate::LiveUpdate::Reset {
            block_id: "reasoning-0".into(),
            kind: crate::LiveBlockKind::Reasoning,
            text: "thought".into(),
        },
        crate::LiveUpdate::Delta {
            block_id: "text-1".into(),
            kind: crate::LiveBlockKind::Text,
            text: "answer".into(),
        },
        crate::LiveUpdate::Ended {
            committed: true,
            committed_seq: Some(4),
        },
    ];
    for update in live {
        events
            .send(crate::RoutedEvent::Live {
                session: session.clone(),
                attempt: "attempt-1".into(),
                update,
            })
            .await
            .unwrap();
        // Previews travel on the dedicated best-effort lane, never the control
        // outbox this test reads for committed updates.
        let envelope = take_envelope(next_live_outbound(&live_lane).await);
        let payload = decrypt(&envelope);
        let whalerein_proto::session_update::Payload::Live(frame) =
            payload.update.unwrap().payload.unwrap()
        else {
            panic!("live update");
        };
        assert_eq!(frame.attempt.as_ref().unwrap().attempt_id, "attempt-1");
        assert_eq!(frame.first_seq, frame.last_seq);
    }

    events
        .send(crate::RoutedEvent::HistoryReset {
            session: session.clone(),
            reason: "projection changed".into(),
        })
        .await
        .unwrap();
    let envelope = take_envelope(published.recv().await.unwrap());
    let payload = decrypt(&envelope);
    let whalerein_proto::session_update::Payload::Reset(reset) =
        payload.update.unwrap().payload.unwrap()
    else {
        panic!("reset update");
    };
    assert_eq!(reset.reason, "projection changed");

    events
        .send(crate::RoutedEvent::Gap {
            instance: "i".into(),
            reason: "overflow".into(),
        })
        .await
        .unwrap();
    let envelope = take_envelope(
        tokio::time::timeout(Duration::from_millis(500), published.recv())
            .await
            .expect("RoutedEvent::Gap must notify the watching client")
            .unwrap(),
    );
    let payload = decrypt(&envelope);
    let whalerein_proto::session_update::Payload::Reset(gap_reset) =
        payload.update.unwrap().payload.unwrap()
    else {
        panic!("gap must emit HistoryReset");
    };
    assert_eq!(gap_reset.reason, "overflow");

    events
        .send(crate::RoutedEvent::RunPhaseChanged {
            session: session.clone(),
            running: true,
        })
        .await
        .unwrap();
    let envelope = take_envelope(published.recv().await.unwrap());
    let payload = decrypt(&envelope);
    let update = payload.update.unwrap();
    assert_eq!(update.watch_id, "watch-1");
    let whalerein_proto::session_update::Payload::State(state) = update.payload.unwrap() else {
        panic!("run phase update");
    };
    assert_eq!(state.revision, 1);
    assert_eq!(state.run_phase, whalerein_proto::RunPhase::Running as i32);
    assert_eq!(state.live_epoch, "watch:watch-1");
    assert_eq!(state.projection_id, "whalerein/hub/v1");

    let approval_id = crate::PublicApprovalId::generate();
    events
        .send(crate::RoutedEvent::ApprovalRequested {
            instance: "i".into(),
            approval: crate::RoutedApproval {
                approval_id: approval_id.clone(),
                session: session.clone(),
                instance: "i".into(),
                tool_name: "bash".into(),
                call_id: "c1".into(),
                reason: "run echo".into(),
                version: 1,
                digest_hex: "00".into(),
                expires_at_unix_ms: 1_000,
                decision: None,
                outcome: None,
            },
        })
        .await
        .unwrap();
    let envelope = take_envelope(published.recv().await.unwrap());
    let payload = decrypt(&envelope);
    let update = payload.update.unwrap();
    let whalerein_proto::session_update::Payload::State(state) = update.payload.unwrap() else {
        panic!("approval requested must emit state revision bump");
    };
    assert_eq!(state.revision, 2);
    assert_eq!(state.run_phase, whalerein_proto::RunPhase::Running as i32);

    events
        .send(crate::RoutedEvent::ApprovalResolved {
            approval: approval_id,
        })
        .await
        .unwrap();
    let envelope = take_envelope(published.recv().await.unwrap());
    let payload = decrypt(&envelope);
    let update = payload.update.unwrap();
    let whalerein_proto::session_update::Payload::State(state) = update.payload.unwrap() else {
        panic!("approval resolved must emit state revision bump");
    };
    assert_eq!(state.revision, 3);
    assert_eq!(state.run_phase, whalerein_proto::RunPhase::Running as i32);

    events
        .send(crate::RoutedEvent::SessionWithdrawn {
            instance: "i".into(),
            session: session.clone(),
        })
        .await
        .unwrap();
    let envelope = take_envelope(published.recv().await.unwrap());
    let payload = decrypt(&envelope);
    let closed = payload.watch_closed.unwrap();
    assert_eq!(closed.watch_id, "watch-1");
    assert_eq!(closed.reason, "session_deleted");
}

/// A single event whose sealed envelope exceeds the 1 MiB WsFrame bound must
/// never reach the transport writer: `Frame::encode` would fail and the writer
/// would recycle the whole relay connection (dropping every device watch). The
/// watch task replaces only such oversized events with a small Reset so the
/// client resynchronizes through bounded history reads; valid events are
/// emitted unchanged.
#[tokio::test]
async fn oversized_watch_events_reset_instead_of_recycling_the_transport() {
    use chacha20poly1305::aead::{Aead, Payload as AeadPayload};
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};

    let (hub, _router, _device) = fixture().await;
    let channel = Arc::new(crate::transport::crypto::SecureChannel::new(
        "channel-1",
        ChannelKeys::from_split(([1u8; 32], [2u8; 32])),
    ));
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let key = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: session.as_str().to_string(),
    };
    let registry = Arc::new(crate::runtime::channel::ChannelRegistry::new());
    let now = crate::util::now_unix_ms();
    registry
        .install(
            crate::runtime::channel::ChannelInstall {
                channel_id: "channel-1".into(),
                device: PHONE.into(),
                grant_id: "grant-1".into(),
                secure: Arc::clone(&channel),
                catalog_changed_events: false,
            },
            now,
        )
        .unwrap();
    let (cancel, cancel_rx) = tokio::sync::oneshot::channel();
    registry
        .install_watch(
            "watch-1".into(),
            "channel-1",
            PHONE,
            session.as_str(),
            now,
            whalerein_proto::RunPhase::Idle as i32,
            cancel,
        )
        .unwrap();
    let watched_registry = Arc::clone(&registry);
    let (sender, mut published) = tokio::sync::mpsc::channel(512);
    let live_lane = Arc::new(super::super::LiveLane::new(
        super::super::LIVE_OUTBOUND_CAPACITY,
    ));
    let (events, receiver) = tokio::sync::mpsc::channel(4);
    tokio::spawn(super::super::run_watch(
        receiver,
        cancel_rx,
        super::super::WatchContext {
            #[cfg(feature = "test-support")]
            fixture_watch_drops: Arc::default(),
            hub,
            device: crate::DeviceId::parse(PHONE).unwrap(),
            registry,
            outbox: super::super::Outbox {
                sender,
                live: Arc::clone(&live_lane),
                overflow: Arc::new(super::super::OverflowSignal::new()),
                direct: None,
            },
            channel: Arc::clone(&channel),
            host_id: "host-1".into(),
            device_id: PHONE.into(),
            watch_id: "watch-1".into(),
            session: key.clone(),
            public_session: session.clone(),
            identity: HostIdentity::generate(),
            authority: "authority".into(),
            instance: "instance".into(),
            session_authorities: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        },
    ));
    let decrypt = |envelope: &whalerein_proto::EventEnvelope| {
        let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
            host_id: "host-1",
            device_id: PHONE,
            channel_id: "channel-1",
            created_at_unix_ms: envelope.created_at_unix_ms,
        });
        let cipher = ChaCha20Poly1305::new_from_slice(&[2u8; 32]).unwrap();
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&envelope.nonce),
                AeadPayload {
                    msg: &envelope.ciphertext,
                    aad: &aad,
                },
            )
            .unwrap();
        whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap()
    };
    // One HistoryBatch carrying a >1 MiB assistant message cannot be framed.
    events
        .send(crate::RoutedEvent::HistoryBatch {
            session: session.clone(),
            from: None,
            messages: vec![crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m-huge".into(),
                delivery_id: None,
                role: "assistant".into(),
                text: "z".repeat(1_200_000),
                blocks: Vec::new(),
            }],
            cursor: crate::HistoryCursor("cursor-huge".into()),
        })
        .await
        .unwrap();
    let envelope = next_published_event(&mut published).await;
    let encoded_len = envelope.encode_to_vec().len();
    assert!(
        encoded_len < (1 << 20),
        "an oversized history event must never be handed to the writer: envelope is {encoded_len} bytes"
    );
    let payload = decrypt(&envelope);
    let update = payload.update.expect("reset update");
    assert_eq!(update.watch_id, "watch-1");
    assert_eq!(update.session.as_ref().unwrap(), &key);
    let whalerein_proto::session_update::Payload::Reset(reset) = update.payload.unwrap() else {
        panic!("an unencodable history event must become a Reset, not a History batch");
    };
    assert_eq!(reset.reason, "source event exceeds the transport budget");
    // The watch cursor still reflects the source head so the client lease can
    // repair; the Reset tells Core to reload through bounded history reads.
    assert_eq!(
        watched_registry.watch_history_head("watch-1").as_deref(),
        Some("cursor-huge")
    );

    // The same guard applies to an unencodable live preview: it is replaced
    // by a reliable Reset instead of being put on the live lane.
    events
        .send(crate::RoutedEvent::Live {
            session: session.clone(),
            attempt: "attempt-huge".into(),
            update: crate::LiveUpdate::Delta {
                block_id: "block-huge".into(),
                kind: crate::LiveBlockKind::Text,
                text: "d".repeat(1_200_000),
            },
        })
        .await
        .unwrap();
    let envelope = next_published_event(&mut published).await;
    assert!(
        envelope.encode_to_vec().len() < (1 << 20),
        "an oversized live preview must not reach the live writer either"
    );
    let payload = decrypt(&envelope);
    let whalerein_proto::session_update::Payload::Reset(live_reset) =
        payload.update.unwrap().payload.unwrap()
    else {
        panic!("an unencodable live preview must become a Reset");
    };
    assert_eq!(
        live_reset.reason,
        "source event exceeds the transport budget"
    );
    assert!(
        live_lane.pop().is_none(),
        "the oversized live preview must not be queued on the live lane"
    );

    // Valid events below the bound still travel unchanged.
    events
        .send(crate::RoutedEvent::HistoryBatch {
            session: session.clone(),
            from: None,
            messages: vec![crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m-small".into(),
                delivery_id: None,
                role: "assistant".into(),
                text: "after guard".into(),
                blocks: Vec::new(),
            }],
            cursor: crate::HistoryCursor("cursor-2".into()),
        })
        .await
        .unwrap();
    let envelope = next_published_event(&mut published).await;
    let payload = decrypt(&envelope);
    let whalerein_proto::session_update::Payload::History(batch) =
        payload.update.unwrap().payload.unwrap()
    else {
        panic!("a valid history event must still be delivered as History");
    };
    assert_eq!(batch.to_cursor, "cursor-2");
    let message = batch.changes[0].message.as_ref().unwrap();
    let whalerein_proto::content_block::Content::Text(text) =
        message.blocks[0].content.as_ref().unwrap()
    else {
        panic!("history text block");
    };
    assert_eq!(text.text, "after guard");
    assert_eq!(
        watched_registry.watch_history_head("watch-1").as_deref(),
        Some("cursor-2")
    );
}

#[tokio::test]
async fn version_checks_follow_the_active_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-v-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let check = || RequestPayload {
        payload: Some(request_payload::Payload::CheckVersions(
            whalerein_proto::CheckVersions {
                session_id: session.clone(),
            },
        )),
    };
    let before = query_host(&router, &mut device, "q-v-none", check()).await;
    assert_eq!(
        before.error_code,
        whalerein_proto::ErrorCode::Expired as i32
    );
    let unknown = query_host(
        &router,
        &mut device,
        "q-v-unknown",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: crate::PublicSessionId::generate().as_str().to_owned(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        unknown.error_code,
        whalerein_proto::ErrorCode::NotFound as i32
    );

    let ready = query(
        &router,
        &mut device,
        "q-v-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.clone(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::WatchReady(ready) = ready.payload.unwrap() else {
        panic!("watch ready");
    };
    let versions = query(&router, &mut device, "q-v-check", check()).await;
    let response_payload::Payload::VersionChecks(versions) = versions.payload.unwrap() else {
        panic!("version checks");
    };
    let first = &versions.checks[0];
    assert_eq!(first.watch_id, ready.watch_id);
    assert_eq!(first.projection_id, "whalerein/hub/v1");
    assert!(!first.live_epoch.is_empty());
}

/// Codex reports `RuntimeState.phase == "active"` while a turn is live. The
/// Host must normalize that to the wire `RUNNING` phase in both the watch
/// baseline and the periodic version check, and return to `IDLE` when the
/// turn ends.
#[tokio::test]
async fn active_runtime_phase_is_running_in_watch_and_version_checks() {
    let (hub, router, mut device, _outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(&hub, shared_spec("reg-active").with_runtime_phase("active")).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let ready = query(
        &router,
        &mut device,
        "q-active-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.clone(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::WatchReady(ready) = ready.payload.unwrap() else {
        panic!("watch ready");
    };
    let watch_id = ready.watch_id.clone();
    assert_eq!(
        ready.state.unwrap().run_phase,
        whalerein_proto::RunPhase::Running as i32,
        "an active Codex thread must report RUNNING in the watch baseline"
    );
    let running = version_check(&router, &mut device, "q-active-check", &session).await;
    assert_eq!(
        running.run_phase,
        whalerein_proto::RunPhase::Running as i32,
        "an active Codex thread must report RUNNING in version checks"
    );
    assert_eq!(running.revision, 0);

    assert!(adapter.set_runtime_phase("reg-active", "idle"));
    assert_eq!(
        adapter.emit(
            "reg-active",
            crate::SourceEvent::RunPhaseChanged {
                session: crate::NativeSessionId("native-1".into()),
                running: false,
            },
        ),
        1
    );
    wait_watch_revision(&router, &watch_id, 1).await;
    let idle = version_check(&router, &mut device, "q-active-idle", &session).await;
    assert_eq!(
        idle.run_phase,
        whalerein_proto::RunPhase::Idle as i32,
        "a completed Codex turn must report IDLE"
    );
    assert_eq!(idle.revision, 1);
}

/// A version check must report the `(revision, run phase)` pair emitted by the
/// watch, never a revision paired with another transition's phase.
///
/// The registry stores the pair atomically with the revision bump, so the check
/// reads one snapshot. The adapter `read_state` barrier is armed to prove the
/// check does not fall back to sampling (and racing) the adapter: the old
/// sample-retry-resample heuristic blocks here instead of answering.
#[tokio::test]
async fn version_checks_keep_revision_and_run_phase_coherent() {
    let (hub, router, mut device, _outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(&hub, shared_spec("reg-race").with_runtime_phase("idle")).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-race-watch", &session).await;

    // The watch baseline installs the initial pair.
    let baseline = version_check(&router, &mut device, "q-race-baseline", &session).await;
    assert_eq!(
        (baseline.revision, baseline.run_phase),
        (0, whalerein_proto::RunPhase::Idle as i32)
    );

    // A transition bumps the revision and records its phase in one registry
    // step.
    assert!(adapter.set_runtime_phase("reg-race", "active"));
    assert_eq!(
        adapter.emit(
            "reg-race",
            crate::SourceEvent::RunPhaseChanged {
                session: crate::NativeSessionId("native-1".into()),
                running: true,
            },
        ),
        1
    );
    wait_watch_revision(&router, &watch_id, 1).await;

    let gate = crate::synthetic::Gate::new();
    assert!(adapter.arm_state_gate("reg-race", gate.clone()));
    let check = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            check = version_check(&router, &mut device, "q-race-check", &session) => check,
            _ = gate.wait_entered() => {
                panic!("a version check must read the watch snapshot, not sample the adapter")
            }
        }
    })
    .await
    .expect("a version check must not block on the adapter");
    assert_eq!(
        (check.revision, check.run_phase),
        (1, whalerein_proto::RunPhase::Running as i32),
        "the check must report the transition's own revision and phase"
    );

    // The reverse transition is equally coherent and still never samples the
    // adapter (the one-shot barrier stays armed).
    assert!(adapter.set_runtime_phase("reg-race", "idle"));
    assert_eq!(
        adapter.emit(
            "reg-race",
            crate::SourceEvent::RunPhaseChanged {
                session: crate::NativeSessionId("native-1".into()),
                running: false,
            },
        ),
        1
    );
    wait_watch_revision(&router, &watch_id, 2).await;
    let idle = version_check(&router, &mut device, "q-race-idle", &session).await;
    assert_eq!(
        (idle.revision, idle.run_phase),
        (2, whalerein_proto::RunPhase::Idle as i32)
    );
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn injected_watch_loss_consumes_only_the_armed_frame_and_session() {
    let (_, router, _) = fixture().await;
    router.fixture_drop_assistant_history("watched".into());
    router.fixture_drop_live_delta("watched".into());

    assert!(!router.fixture_watch_drops.history.consume("sibling"));
    assert!(!router.fixture_watch_drops.delta.consume("sibling"));
    assert_eq!(router.fixture_dropped_assistant_history(), 0);
    assert_eq!(router.fixture_dropped_live_deltas(), 0);

    assert!(router.fixture_watch_drops.history.consume("watched"));
    assert_eq!(router.fixture_dropped_assistant_history(), 1);
    assert_eq!(router.fixture_dropped_live_deltas(), 0);
    assert!(!router.fixture_watch_drops.history.consume("watched"));

    assert!(router.fixture_watch_drops.delta.consume("watched"));
    assert_eq!(router.fixture_dropped_live_deltas(), 1);
    assert!(!router.fixture_watch_drops.delta.consume("watched"));
}

#[tokio::test]
async fn internal_dispatch_error_records_sanitized_diagnostic_with_trace_id() {
    let (hub, router, mut device) = fixture().await;
    let diagnostics = Arc::new(crate::observe::Diagnostics::new());
    let metrics = Arc::new(crate::transport::router::HubMetrics::new());
    router.set_diagnostics(Arc::clone(&diagnostics));
    router.set_hub_metrics(Arc::clone(&metrics));
    attach_shared(&hub, "reg-int-err").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    // Closing the Hub makes `watch_session` fail inside dispatch with
    // `HubError::Closed`, which maps to `ErrorCode::Internal`.
    hub.close();
    let expires = crate::util::now_unix_ms() + 30_000;
    let request_aad = aad(&device, "q-int-watch", expires);
    let payload = RequestPayload {
        payload: Some(request_payload::Payload::WatchSession(
            whalerein_proto::WatchSession {
                session_id: session,
                interests: Some(whalerein_proto::ObservationInterests {
                    conversation: true,
                    questions: false,
                }),
            },
        )),
    };
    let frame = device.seal(&request_aad, &payload);
    let mut watch_request = request(
        "q-int-watch",
        RequestKind::Query,
        &device,
        frame.encode_to_vec(),
    );
    watch_request.expires_at_unix_ms = expires;
    watch_request.trace_id = "trace-internal-watch-1".into();
    let result = router
        .handle(watch_request)
        .await
        .expect("failed host result");
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Failed as i32);
    assert_eq!(result.error_code, ErrorCode::Internal as i32);
    assert_eq!(result.error_message, "hub is closed");

    let recent = diagnostics.recent();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].code, "request_internal_error");
    assert_eq!(recent[0].trace_id, "trace-internal-watch-1");
    assert!(
        recent[0]
            .message
            .contains("watch_session failed with internal error: hub is closed"),
        "unexpected diagnostic message: {}",
        recent[0].message
    );
    assert_eq!(metrics.errors_total(), 1);

    // Without a diagnostics ring installed, the fallback logging path still
    // succeeds cleanly on internal errors.
    let (hub_no_diag, router_no_diag, mut device_no_diag) = fixture().await;
    attach_shared(&hub_no_diag, "reg-int-nodiag").await;
    establish(&router_no_diag, &mut device_no_diag).await;
    hub_no_diag.close();
    let expires = crate::util::now_unix_ms() + 30_000;
    let request_aad = aad(&device_no_diag, "q-int-nodiag", expires);
    let payload = RequestPayload {
        payload: Some(request_payload::Payload::ListSessions(ListSessions {
            instance_id: None,
            ..Default::default()
        })),
    };
    let frame = device_no_diag.seal(&request_aad, &payload);
    let mut request_no_diag = request(
        "q-int-nodiag",
        RequestKind::Query,
        &device_no_diag,
        frame.encode_to_vec(),
    );
    request_no_diag.expires_at_unix_ms = expires;
    request_no_diag.trace_id = "trace-no-diag".into();
    let result_no_diag = router_no_diag
        .handle(request_no_diag)
        .await
        .expect("failed host result without diagnostics");
    assert_eq!(result_no_diag.error_code, ErrorCode::Internal as i32);
}

#[test]
fn safe_internal_detail_redacts_normalizes_and_bounds_text() {
    use super::super::requests::request_payload_name;
    use crate::observe::logging::sanitize_detail;
    use whalerein_proto::request_payload::Payload;

    assert_eq!(sanitize_detail("   \n\t "), "internal error");
    assert_eq!(
        sanitize_detail("line1\nBearer secret-token-123\r\ntail"),
        "line1 Bearer [REDACTED]  tail"
    );
    let long = "é".repeat(150);
    let bounded = sanitize_detail(&long);
    assert!(bounded.len() <= 200);
    assert!(bounded.chars().all(|ch| ch == 'é'));

    let cases: &[(Option<Payload>, &str)] = &[
        (
            Some(Payload::ListSessions(Default::default())),
            "list_sessions",
        ),
        (
            Some(Payload::ListSources(Default::default())),
            "list_sources",
        ),
        (
            Some(Payload::GetRuntimeSnapshot(Default::default())),
            "get_runtime_snapshot",
        ),
        (Some(Payload::GetSession(Default::default())), "get_session"),
        (
            Some(Payload::GetApproval(Default::default())),
            "get_approval",
        ),
        (
            Some(Payload::GetCommandResult(Default::default())),
            "get_command_result",
        ),
        (
            Some(Payload::SendMessage(Default::default())),
            "send_message",
        ),
        (Some(Payload::Interrupt(Default::default())), "interrupt"),
        (
            Some(Payload::ResolveApproval(Default::default())),
            "resolve_approval",
        ),
        (Some(Payload::Ping(Default::default())), "ping"),
        (
            Some(Payload::ListApprovals(Default::default())),
            "list_approvals",
        ),
        (
            Some(Payload::ReadHistory(Default::default())),
            "read_history",
        ),
        (
            Some(Payload::WatchSession(Default::default())),
            "watch_session",
        ),
        (
            Some(Payload::CheckVersions(Default::default())),
            "check_versions",
        ),
        (
            Some(Payload::UnwatchSession(Default::default())),
            "unwatch_session",
        ),
        (
            Some(Payload::ReadMessageReply(Default::default())),
            "read_message_reply",
        ),
        (
            Some(Payload::GetHostCapabilities(Default::default())),
            "get_host_capabilities",
        ),
        (Some(Payload::ListModels(Default::default())), "list_models"),
        (
            Some(Payload::ReadSessionModel(Default::default())),
            "read_session_model",
        ),
        (
            Some(Payload::SelectSessionModel(Default::default())),
            "select_session_model",
        ),
        (
            Some(Payload::WaitSession(Default::default())),
            "wait_session",
        ),
        (
            Some(Payload::CancelSessionWait(Default::default())),
            "cancel_session_wait",
        ),
        (
            Some(Payload::ReadWaitState(Default::default())),
            "read_wait_state",
        ),
        (
            Some(Payload::CreateSession(Default::default())),
            "create_session",
        ),
        (
            Some(Payload::ReadPendingQueue(Default::default())),
            "read_pending_queue",
        ),
        (
            Some(Payload::UpdatePendingQueue(Default::default())),
            "update_pending_queue",
        ),
        (
            Some(Payload::ListQuestions(Default::default())),
            "list_questions",
        ),
        (
            Some(Payload::GetQuestion(Default::default())),
            "get_question",
        ),
        (
            Some(Payload::AnswerQuestion(Default::default())),
            "answer_question",
        ),
        (
            Some(Payload::CancelQuestion(Default::default())),
            "cancel_question",
        ),
        (
            Some(Payload::CancelQuestionAnswer(Default::default())),
            "cancel_question_answer",
        ),
        (
            Some(Payload::ForkSession(Default::default())),
            "fork_session",
        ),
        (
            Some(Payload::OpenAttachment(Default::default())),
            "open_attachment",
        ),
        (None, "unspecified"),
    ];
    for (payload, expected) in cases {
        assert_eq!(
            request_payload_name(&RequestPayload {
                payload: payload.clone(),
            }),
            *expected
        );
    }
}

/// A remote adapter `RejectCode::Busy` on `watch` must fail immediately on the
/// first attempt rather than triggering the local `WatchPermit` handoff retry
/// loop (100 attempts).
#[tokio::test]
async fn remote_watch_busy_is_not_retried_by_permit_wait() {
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BusyWatchConnection {
        identity: crate::InstanceIdentity,
        capabilities: crate::CapabilitySet,
        watch_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl crate::AgentConnection for BusyWatchConnection {
        fn identity(&self) -> &crate::InstanceIdentity {
            &self.identity
        }
        fn capabilities(&self) -> &crate::CapabilitySet {
            &self.capabilities
        }
        async fn list_sessions(
            &self,
            _cursor: Option<String>,
        ) -> Result<crate::SessionPage, crate::AdapterError> {
            Ok(crate::adapter::complete_page(vec![crate::SessionSummary {
                native_id: crate::NativeSessionId("busy-native-1".into()),
                title: "Busy".into(),
                cwd: None,
                updated_at_unix_ms: 1_700_000_000_000,
                scope: crate::ScopeProof {
                    store_id: None,
                    proved_membership: true,
                    evidence: "isolated".into(),
                },
                verified_target: true,
                running: false,
                queued_prompts: 0,
                archived: false,
                needs_confirmation: false,
            }]))
        }
        async fn read_history(
            &self,
            _session: &crate::NativeSessionId,
            _cursor: Option<crate::HistoryCursor>,
            _limit: usize,
        ) -> Result<crate::HistoryPage, crate::AdapterError> {
            Err(crate::AdapterError::Unsupported)
        }
        async fn read_state(
            &self,
            session: &crate::NativeSessionId,
        ) -> Result<crate::RuntimeState, crate::AdapterError> {
            Ok(crate::RuntimeState {
                session: session.clone(),
                phase: "idle".into(),
                turn: None,
                selected_model: None,
                selected_effort: None,
                model_read: None,
            })
        }
        async fn watch(
            &self,
            _session: &crate::NativeSessionId,
            _interests: crate::Interests,
        ) -> Result<crate::WatchStream, crate::AdapterError> {
            self.watch_calls.fetch_add(1, Ordering::SeqCst);
            Err(crate::AdapterError::Rejected(crate::RejectCode::Busy))
        }
        async fn execute(
            &self,
            _command: crate::NativeCommand,
        ) -> Result<crate::ExecutionOutcome, crate::AdapterError> {
            Err(crate::AdapterError::Unsupported)
        }
    }

    struct BusyWatchAdapter {
        connection: Arc<BusyWatchConnection>,
    }

    #[async_trait]
    impl crate::AgentAdapter for BusyWatchAdapter {
        fn product_key(&self) -> &'static str {
            "busy-watch"
        }
        async fn discover(&self) -> Result<Vec<crate::AgentCandidate>, crate::AdapterError> {
            Ok(vec![crate::AgentCandidate {
                product: "busy-watch".into(),
                agent_key: "busy-watch-profile".into(),
                profile: "default".into(),
                locator: None,
                display_hint: "default".into(),
                instance_id: Some("inc-busy-1".into()),
                registration_key: "reg-busy-watch".into(),
                label: "Busy Watch".into(),
                endpoint: crate::EndpointRef {
                    fingerprint: "fp-busy-watch".into(),
                    descriptor: "mem://busy-watch".into(),
                },
                store: crate::StoreKind::Isolated,
                install: crate::InstallState::Installed,
                live: true,
            }])
        }
        async fn attach(
            &self,
            _candidate: &crate::AgentCandidate,
        ) -> Result<crate::AttachedInstance, crate::AdapterError> {
            Ok(crate::AttachedInstance {
                identity: self.connection.identity.clone(),
                capabilities: self.connection.capabilities.clone(),
                features: Default::default(),
                connection: self.connection.clone(),
            })
        }
    }

    let (hub, router, mut device, _outbox) = fixture_with_outbox().await;
    let watch_calls = Arc::new(AtomicUsize::new(0));
    let connection = Arc::new(BusyWatchConnection {
        identity: crate::InstanceIdentity {
            product_key: "busy-watch".into(),
            registration: "reg-busy-watch".into(),
            incarnation: "inc-busy-1".into(),
            label: "Busy Watch".into(),
            store: crate::StoreKind::Isolated,
        },
        capabilities: [
            crate::OperationKind::ListSessions,
            crate::OperationKind::ReadState,
            crate::OperationKind::Watch,
        ]
        .into_iter()
        .collect(),
        watch_calls: Arc::clone(&watch_calls),
    });
    hub.register_adapter(Arc::new(BusyWatchAdapter { connection }))
        .expect("register");
    let source = hub
        .discover()
        .await
        .expect("discover")
        .into_iter()
        .find(|s| s.product_key == "busy-watch")
        .expect("source");
    let attached = hub.attach(&source).await.expect("attach");
    hub.set_checked(&attached.public_id, true).expect("check");
    hub.refresh_inventory(&attached.public_id)
        .await
        .expect("refresh");

    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let expires = crate::util::now_unix_ms() + 30_000;
    let request_aad = aad(&device, "q-busy-watch", expires);
    let payload = RequestPayload {
        payload: Some(request_payload::Payload::WatchSession(
            whalerein_proto::WatchSession {
                session_id: session,
                interests: None,
            },
        )),
    };
    let frame = device.seal(&request_aad, &payload);
    let mut watch_request = request(
        "q-busy-watch",
        RequestKind::Query,
        &device,
        frame.encode_to_vec(),
    );
    watch_request.expires_at_unix_ms = expires;
    watch_request.trace_id = "trace-busy-watch".into();
    let response = router
        .handle(watch_request)
        .await
        .expect("failed host result");
    assert_eq!(response.error_code, ErrorCode::Conflict as i32);
    assert_eq!(
        watch_calls.load(Ordering::SeqCst),
        1,
        "remote Busy rejection must not be retried by the local permit-wait loop"
    );
}

#[tokio::test]
async fn permit_wait_revalidates_target_after_uncheck_and_does_not_open_watch() {
    let (hub, router, mut device) = fixture_with_limits(crate::IsolationConfig {
        max_watches_per_instance: 1,
        ..Default::default()
    })
    .await;
    let _adapter = attach_shared(&hub, "reg-revalidate").await;
    let agent_id = hub.alert_targets().expect("targets")[0].instance.clone();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let session_id = crate::types::PublicSessionId::from_hex(&session).expect("session id");
    let device_id = crate::types::DeviceId::parse(device.id.clone()).expect("device id");

    // Hold the only watch permit for this instance.
    let first_watch = hub
        .watch(&device_id, &session_id)
        .await
        .expect("first watch holds permit");

    // Start a second watch that must wait for the local permit.
    let hub_wait = std::sync::Arc::clone(&hub);
    let device_wait = device_id.clone();
    let session_wait = session_id.clone();
    let waiter = tokio::spawn(async move {
        hub_wait
            .watch_with_permit_wait(&device_wait, &session_wait)
            .await
    });

    // Give the waiter a moment to enter the permit-wait loop, then uncheck the
    // instance and release the first watch permit.
    tokio::time::sleep(Duration::from_millis(30)).await;
    hub.set_checked(&agent_id, false).expect("uncheck instance");
    drop(first_watch);

    let err = match waiter.await.expect("join waiter") {
        Ok(_) => panic!("waiter must reject after instance is unchecked"),
        Err(error) => error,
    };
    assert!(
        matches!(
            err,
            crate::HubError::NotChecked | crate::HubError::StaleTarget
        ),
        "expected NotChecked or StaleTarget after uncheck during permit wait, got {err:?}"
    );
}

/// A source `Gap` can swallow the `RunPhaseChanged` that ended a turn. The open
/// watch still emitted its `Reset`, but `CheckVersions` reports the registry's
/// stored `(revision, run_phase)` pair as authoritative; without a bounded
/// resample after the gap the device lease would keep reporting Running until
/// the next turn boundary or a full reattach.
#[tokio::test]
async fn source_gap_resamples_run_phase_for_open_watch() {
    let (hub, router, mut device, _outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-gap-phase").with_runtime_phase("running"),
    )
    .await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-gap-phase-watch", &session).await;
    let running = version_check(&router, &mut device, "q-gap-phase-before", &session).await;
    assert_eq!(running.watch_id, watch_id);
    assert_eq!(
        (running.revision, running.run_phase),
        (0, whalerein_proto::RunPhase::Running as i32),
        "the watch opens with the adapter's running phase"
    );

    // The turn ended, but the transition frame was lost in a source gap: the
    // adapter runtime phase is authoritative and no RunPhaseChanged arrives.
    assert!(adapter.set_runtime_phase("reg-gap-phase", "idle"));
    assert_eq!(
        adapter.emit(
            "reg-gap-phase",
            crate::SourceEvent::Gap {
                scope: "native-1".into(),
                reason: "overflow".into(),
            },
        ),
        1
    );

    let mut after = version_check(&router, &mut device, "q-gap-phase-after-0", &session).await;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    let mut attempts = 1;
    while (after.revision, after.run_phase) != (1, whalerein_proto::RunPhase::Idle as i32)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
        after = version_check(
            &router,
            &mut device,
            &format!("q-gap-phase-after-{attempts}"),
            &session,
        )
        .await;
        attempts += 1;
    }
    assert_eq!(
        (after.revision, after.run_phase),
        (1, whalerein_proto::RunPhase::Idle as i32),
        "a gap must resample the authoritative run phase and publish corrected State"
    );
}

/// `HistoryReset` hides the same read-only phase transitions as a `Gap`; the
/// reverse direction (Idle -> Running) must also be resampled so a running
/// turn does not stay presented as Idle after a projection reset.
#[tokio::test]
async fn source_history_reset_resamples_run_phase_for_open_watch() {
    let (hub, router, mut device, _outbox) = fixture_with_outbox().await;
    let adapter = attach_spec(
        &hub,
        shared_spec("reg-reset-phase").with_runtime_phase("idle"),
    )
    .await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-reset-phase-watch", &session).await;
    let idle = version_check(&router, &mut device, "q-reset-phase-before", &session).await;
    assert_eq!(idle.watch_id, watch_id);
    assert_eq!(
        (idle.revision, idle.run_phase),
        (0, whalerein_proto::RunPhase::Idle as i32),
        "the watch opens with the adapter's idle phase"
    );

    assert!(adapter.set_runtime_phase("reg-reset-phase", "running"));
    assert_eq!(
        adapter.emit(
            "reg-reset-phase",
            crate::SourceEvent::HistoryReset {
                session: crate::NativeSessionId("native-1".into()),
                reason: "projection reset".into(),
            },
        ),
        1
    );

    let mut after = version_check(&router, &mut device, "q-reset-phase-after-0", &session).await;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    let mut attempts = 1;
    while (after.revision, after.run_phase) != (1, whalerein_proto::RunPhase::Running as i32)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
        after = version_check(
            &router,
            &mut device,
            &format!("q-reset-phase-after-{attempts}"),
            &session,
        )
        .await;
        attempts += 1;
    }
    assert_eq!(
        (after.revision, after.run_phase),
        (1, whalerein_proto::RunPhase::Running as i32),
        "a history reset must resample the authoritative run phase and publish corrected State"
    );
}

/// A source watch stream that ends without an explicit `SessionWithdrawn`
/// (the owning DSH/OpenCode/Codex process exited, the adapter connection
/// dropped, or a source watcher was lost) is a transport interruption, not a
/// deletion. The device must receive a `Reset` so Core resynchronizes and keeps
/// watching; only an explicit `RoutedEvent::SessionWithdrawn` may emit the
/// terminal `watch_closed` that Core maps to `SessionDeleted`.
#[tokio::test]
async fn source_stream_end_resets_instead_of_terminal_watch_close() {
    use chacha20poly1305::aead::{Aead, Payload as AeadPayload};
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};

    let (hub, _router, _device) = fixture().await;
    let channel = Arc::new(crate::transport::crypto::SecureChannel::new(
        "channel-1",
        ChannelKeys::from_split(([1u8; 32], [2u8; 32])),
    ));
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let key = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: session.as_str().to_string(),
    };
    let registry = Arc::new(crate::runtime::channel::ChannelRegistry::new());
    let now = crate::util::now_unix_ms();
    registry
        .install(
            crate::runtime::channel::ChannelInstall {
                channel_id: "channel-1".into(),
                device: PHONE.into(),
                grant_id: "grant-1".into(),
                secure: Arc::clone(&channel),
                catalog_changed_events: false,
            },
            now,
        )
        .unwrap();
    let (cancel, cancel_rx) = tokio::sync::oneshot::channel();
    registry
        .install_watch(
            "watch-1".into(),
            "channel-1",
            PHONE,
            session.as_str(),
            now,
            whalerein_proto::RunPhase::Running as i32,
            cancel,
        )
        .unwrap();
    let (sender, mut published) = tokio::sync::mpsc::channel(512);
    let live_lane = Arc::new(super::super::LiveLane::new(
        super::super::LIVE_OUTBOUND_CAPACITY,
    ));
    let (events, receiver) = tokio::sync::mpsc::channel(4);
    tokio::spawn(super::super::run_watch(
        receiver,
        cancel_rx,
        super::super::WatchContext {
            #[cfg(feature = "test-support")]
            fixture_watch_drops: Arc::default(),
            hub,
            device: crate::DeviceId::parse(PHONE).unwrap(),
            registry,
            outbox: super::super::Outbox {
                sender,
                live: Arc::clone(&live_lane),
                overflow: Arc::new(super::super::OverflowSignal::new()),
                direct: None,
            },
            channel: Arc::clone(&channel),
            host_id: "host-1".into(),
            device_id: PHONE.into(),
            watch_id: "watch-1".into(),
            session: key.clone(),
            public_session: session.clone(),
            identity: HostIdentity::generate(),
            authority: "authority".into(),
            instance: "instance".into(),
            session_authorities: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        },
    ));

    // One normal committed update, then the source stream ends abruptly
    // without any explicit withdrawal (process exit / connection drop).
    events
        .send(crate::RoutedEvent::HistoryReset {
            session: session.clone(),
            reason: "projection changed".into(),
        })
        .await
        .unwrap();
    let envelope = take_envelope(
        tokio::time::timeout(Duration::from_secs(2), published.recv())
            .await
            .expect("reset before stream end")
            .unwrap(),
    );
    let payload = {
        let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
            host_id: "host-1",
            device_id: PHONE,
            channel_id: "channel-1",
            created_at_unix_ms: envelope.created_at_unix_ms,
        });
        let cipher = ChaCha20Poly1305::new_from_slice(&[2u8; 32]).unwrap();
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&envelope.nonce),
                AeadPayload {
                    msg: &envelope.ciphertext,
                    aad: &aad,
                },
            )
            .unwrap();
        whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap()
    };
    assert!(payload.watch_closed.is_none());
    assert!(matches!(
        payload.update.unwrap().payload.unwrap(),
        whalerein_proto::session_update::Payload::Reset(_)
    ));

    drop(events);
    let envelope = take_envelope(
        tokio::time::timeout(Duration::from_secs(2), published.recv())
            .await
            .expect("a source stream end must notify the watching device")
            .unwrap(),
    );
    let payload = {
        let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
            host_id: "host-1",
            device_id: PHONE,
            channel_id: "channel-1",
            created_at_unix_ms: envelope.created_at_unix_ms,
        });
        let cipher = ChaCha20Poly1305::new_from_slice(&[2u8; 32]).unwrap();
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&envelope.nonce),
                AeadPayload {
                    msg: &envelope.ciphertext,
                    aad: &aad,
                },
            )
            .unwrap();
        whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap()
    };
    assert!(
        payload.watch_closed.is_none(),
        "a source stream end is not proof of deletion: {:?}",
        payload.watch_closed
    );
    let update = payload.update.expect("stream end must emit a Reset update");
    assert_eq!(update.watch_id, "watch-1");
    let whalerein_proto::session_update::Payload::Reset(reset) = update.payload.unwrap() else {
        panic!("source stream end must emit Reset so Core reconnects");
    };
    assert_eq!(reset.reason, "source_watch_ended");
    // The task ends after the Reset: no duplicate terminal close follows.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), published.recv())
            .await
            .map(|event| event.is_none())
            .unwrap_or(true),
        "no further event after the terminal Reset"
    );
}

/// An explicit unwatch / local shutdown cancels the watch task silently: no
/// Reset and no terminal close may be emitted for a watch the device dropped.
#[tokio::test]
async fn cancelled_watch_task_emits_no_reset_or_close() {
    let (hub, _router, _device) = fixture().await;
    let channel = Arc::new(crate::transport::crypto::SecureChannel::new(
        "channel-1",
        ChannelKeys::from_split(([1u8; 32], [2u8; 32])),
    ));
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let key = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: session.as_str().to_string(),
    };
    let registry = Arc::new(crate::runtime::channel::ChannelRegistry::new());
    let now = crate::util::now_unix_ms();
    registry
        .install(
            crate::runtime::channel::ChannelInstall {
                channel_id: "channel-1".into(),
                device: PHONE.into(),
                grant_id: "grant-1".into(),
                secure: Arc::clone(&channel),
                catalog_changed_events: false,
            },
            now,
        )
        .unwrap();
    let (cancel, cancel_rx) = tokio::sync::oneshot::channel();
    registry
        .install_watch(
            "watch-1".into(),
            "channel-1",
            PHONE,
            session.as_str(),
            now,
            whalerein_proto::RunPhase::Idle as i32,
            cancel,
        )
        .unwrap();
    let (sender, mut published) = tokio::sync::mpsc::channel(512);
    let live_lane = Arc::new(super::super::LiveLane::new(
        super::super::LIVE_OUTBOUND_CAPACITY,
    ));
    let (_events, receiver) = tokio::sync::mpsc::channel::<crate::RoutedEvent>(4);
    let hub_registry = Arc::clone(&registry);
    let task = tokio::spawn(super::super::run_watch(
        receiver,
        cancel_rx,
        super::super::WatchContext {
            #[cfg(feature = "test-support")]
            fixture_watch_drops: Arc::default(),
            hub,
            device: crate::DeviceId::parse(PHONE).unwrap(),
            registry,
            outbox: super::super::Outbox {
                sender,
                live: Arc::clone(&live_lane),
                overflow: Arc::new(super::super::OverflowSignal::new()),
                direct: None,
            },
            channel: Arc::clone(&channel),
            host_id: "host-1".into(),
            device_id: PHONE.into(),
            watch_id: "watch-1".into(),
            session: key,
            public_session: session,
            identity: HostIdentity::generate(),
            authority: "authority".into(),
            instance: "instance".into(),
            session_authorities: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        },
    ));
    // Dropping/cancelling the installed watch (explicit unwatch, channel
    // close, or local shutdown) sends the task's cancel signal.
    assert!(hub_registry.remove_watch("watch-1", None));
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("cancelled watch task must stop")
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), published.recv())
            .await
            .map(|event| event.is_none())
            .unwrap_or(true),
        "a cancelled watch must not emit Reset or a terminal close"
    );
}
