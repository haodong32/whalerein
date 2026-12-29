//! Focused observation tests. AC IDs are part of each test name.

use super::*;
use crate::api::test_support::FakeAccess;
use crate::api::test_support::TestWsPeer;
use crate::api::{
    CoreOptions, MemorySecretStore, PairingDecision, QuestionAnswer, QuestionFreshness,
};
use prost::Message;
use tokio::net::TcpListener;
use whalerein_proto::{
    EventEnvelope, EventPayload, PayloadPurpose, PayloadReference, SessionKey as WireSessionKey,
    SessionUpdate,
};

async fn setup(sync_history: bool) -> (tempfile::TempDir, Core, FakeAccess, TcpListener) {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: Arc::new(MemorySecretStore::new()),
    })
    .unwrap();
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let key = SessionKey::new("host-1", "session-1").unwrap();
    if sync_history {
        core.sync_session(&key).await.unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    core.config.write().unwrap().as_mut().unwrap().ws_url = Some(format!(
        "ws://{}{}",
        listener.local_addr().unwrap(),
        whalerein_endpoint::WS_PATH
    ));
    // The fixture switches the transport after the initial HTTP bootstrap.
    // Stop the connection opened against the fake Access relay so the
    // observation attaches to this raw peer.
    core.disconnect_host("host-1");
    (dir, core, access, listener)
}

async fn subscribe(listener: &TcpListener) -> TestWsPeer {
    let (stream, _) = listener.accept().await.unwrap();
    let mut peer = crate::api::test_support::accept_ws_peer(stream).await;
    crate::api::test_support::complete_device_handshake(&mut peer).await;
    // Give the client's owner one scheduling window to attach its watch before
    // the fixture publishes, so a delivery is never lost to the attach race.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    peer
}

/// Publish a live-class preview envelope on the device live channel.
async fn publish(stream: &mut TestWsPeer, envelope: EventEnvelope) {
    let channel = crate::access::device_live_channel(&envelope.host_id, &envelope.device_id);
    publish_on(stream, &channel, envelope).await;
}

/// Publish a control-class envelope on the device control event channel.
async fn publish_control(stream: &mut TestWsPeer, envelope: EventEnvelope) {
    let channel = crate::access::device_event_channel(&envelope.host_id, &envelope.device_id);
    publish_on(stream, &channel, envelope).await;
}

async fn publish_on(stream: &mut TestWsPeer, channel: &str, envelope: EventEnvelope) {
    crate::api::test_support::deliver(
        stream,
        channel,
        Vec::new(),
        envelope.encode_to_vec(),
        false,
        0,
    )
    .await;
}

fn seal(core: &Core, update: SessionUpdate) -> EventEnvelope {
    let channel = core.runtime.channel("host-1").unwrap();
    let aad = crate::security::EventAad {
        host_id: channel.host_id(),
        device_id: channel.device_id(),
        channel_id: channel.channel_id(),
        created_at_unix_ms: 1,
    };
    let bytes = EventPayload {
        watch_closed: None,
        update: Some(update),
        catalog_changed: None,
    }
    .encode_to_vec();
    let frame = channel.seal_event(&aad, &bytes).unwrap();
    EventEnvelope {
        host_id: channel.host_id().into(),
        device_id: channel.device_id().into(),
        channel_id: channel.channel_id().into(),
        created_at_unix_ms: 1,
        nonce: frame.nonce,
        ciphertext: frame.ciphertext,
        relay_version: 6,
        ..Default::default()
    }
}

fn preview_event(core: &Core, session: &str, watch: &str, text: &str) -> EventEnvelope {
    use whalerein_proto::{AttemptRef, LiveFrame};
    seal(
        core,
        SessionUpdate {
            watch_id: watch.into(),
            session: Some(WireSessionKey {
                host_id: "host-1".into(),
                session_id: session.into(),
            }),
            payload: Some(session_update::Payload::Live(LiveFrame {
                attempt: Some(AttemptRef {
                    live_epoch: "epoch".into(),
                    attempt_id: "a".into(),
                }),
                block_id: "text".into(),
                first_seq: 1,
                last_seq: 1,
                payload: Some(whalerein_proto::live_frame::Payload::Delta(
                    whalerein_proto::LiveBlockDelta {
                        kind: whalerein_proto::BlockKind::Text as i32,
                        text: text.into(),
                    },
                )),
            })),
        },
    )
}

fn live_frame_event(
    core: &Core,
    session: &str,
    watch: &str,
    seq: u64,
    payload: whalerein_proto::live_frame::Payload,
) -> EventEnvelope {
    use whalerein_proto::{AttemptRef, LiveFrame};
    seal(
        core,
        SessionUpdate {
            watch_id: watch.into(),
            session: Some(WireSessionKey {
                host_id: "host-1".into(),
                session_id: session.into(),
            }),
            payload: Some(session_update::Payload::Live(LiveFrame {
                attempt: Some(AttemptRef {
                    live_epoch: "epoch".into(),
                    attempt_id: "a".into(),
                }),
                block_id: "text".into(),
                first_seq: seq,
                last_seq: seq,
                payload: Some(payload),
            })),
        },
    )
}

fn delta_event(core: &Core, session: &str, watch: &str, seq: u64, text: &str) -> EventEnvelope {
    live_frame_event(
        core,
        session,
        watch,
        seq,
        whalerein_proto::live_frame::Payload::Delta(whalerein_proto::LiveBlockDelta {
            kind: whalerein_proto::BlockKind::Text as i32,
            text: text.into(),
        }),
    )
}

fn state_event(core: &Core, session: &str, watch: &str, revision: u64) -> EventEnvelope {
    state_event_with_projection(core, session, watch, revision, "projection-1")
}

fn state_event_with_projection(
    core: &Core,
    session: &str,
    watch: &str,
    revision: u64,
    projection: &str,
) -> EventEnvelope {
    seal(
        core,
        SessionUpdate {
            watch_id: watch.into(),
            session: Some(WireSessionKey {
                host_id: "host-1".into(),
                session_id: session.into(),
            }),
            payload: Some(session_update::Payload::State(
                whalerein_proto::SessionState {
                    session: Some(WireSessionKey {
                        host_id: "host-1".into(),
                        session_id: session.into(),
                    }),
                    live_epoch: "epoch".into(),
                    revision,
                    history_head: "bookmark:committed".into(),
                    run_phase: whalerein_proto::RunPhase::Idle as i32,
                    questions: None,
                    projection_id: projection.into(),
                },
            )),
        },
    )
}

fn history_event(
    core: &Core,
    session: &str,
    watch: &str,
    batch: whalerein_proto::HistoryBatch,
) -> EventEnvelope {
    seal(
        core,
        SessionUpdate {
            watch_id: watch.into(),
            session: Some(WireSessionKey {
                host_id: "host-1".into(),
                session_id: session.into(),
            }),
            payload: Some(session_update::Payload::History(batch)),
        },
    )
}

fn question_event(
    core: &Core,
    session: &str,
    watch: &str,
    descriptor: whalerein_proto::QuestionDescriptor,
) -> EventEnvelope {
    seal(
        core,
        SessionUpdate {
            watch_id: watch.into(),
            session: Some(WireSessionKey {
                host_id: "host-1".into(),
                session_id: session.into(),
            }),
            payload: Some(session_update::Payload::Questions(descriptor)),
        },
    )
}

fn proto_batch(session: &str, batch_id: &str) -> whalerein_proto::QuestionBatch {
    whalerein_proto::QuestionBatch {
        session_id: session.into(),
        batch_id: batch_id.into(),
        source_epoch: "native".into(),
        version: 1,
        digest: vec![3; 32],
        phase: whalerein_proto::QuestionPhase::QuestionContinued as i32,
        questions: vec![whalerein_proto::QuestionItem {
            id: "q".into(),
            question: "Synthetic question".into(),
            options: vec![whalerein_proto::QuestionOption {
                label: "A".into(),
                description: None,
            }],
            ..Default::default()
        }],
        answerable: true,
        content_unavailable: false,
    }
}

fn proto_stamp(revision: u64) -> whalerein_proto::QuestionStamp {
    whalerein_proto::QuestionStamp {
        observation_epoch: "question-epoch-1".into(),
        revision,
    }
}

fn proto_page(
    revision: u64,
    next_cursor: &str,
    complete: bool,
    batches: Vec<whalerein_proto::QuestionBatch>,
) -> whalerein_proto::QuestionPage {
    whalerein_proto::QuestionPage {
        batches,
        next_cursor: next_cursor.into(),
        stamp: Some(proto_stamp(revision)),
        complete,
    }
}

fn descriptor_with(revision: u64) -> whalerein_proto::QuestionDescriptor {
    whalerein_proto::QuestionDescriptor {
        availability: whalerein_proto::QuestionAvailability::Available as i32,
        unavailable_code: String::new(),
        stamp: Some(proto_stamp(revision)),
    }
}

fn spawn_peer(
    listener: TcpListener,
) -> (
    tokio::sync::mpsc::UnboundedSender<EventEnvelope>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<EventEnvelope>();
    let task = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        while let Some(envelope) = rx.recv().await {
            // Question descriptors are control-class intent.
            publish_control(&mut stream, envelope).await;
        }
    });
    (tx, task)
}

async fn next_event(observation: &mut SessionObservation) -> SessionEvent {
    next_event_within(observation, Duration::from_secs(5)).await
}

async fn next_event_within(
    observation: &mut SessionObservation,
    deadline: Duration,
) -> SessionEvent {
    tokio::time::timeout(deadline, observation.next_event())
        .await
        .expect("observation produced no event")
        .expect("observation ended")
}

async fn wait_question(
    observation: &mut SessionObservation,
    want: impl Fn(&QuestionView) -> bool,
) -> QuestionView {
    wait_question_within(observation, Duration::from_secs(5), want).await
}

async fn wait_question_within(
    observation: &mut SessionObservation,
    deadline: Duration,
    want: impl Fn(&QuestionView) -> bool,
) -> QuestionView {
    for _ in 0..20 {
        let event = next_event_within(observation, deadline).await;
        if let SessionEventPayload::Questions(view) = event.payload {
            if want(&view) {
                return view;
            }
        }
    }
    panic!("expected question view was not delivered")
}

#[test]
fn session_observation_ac_01_interests_select_only_requested_facets() {
    assert_eq!(
        ObservationInterests::conversation(),
        ObservationInterests {
            conversation: true,
            recent_page: None,
            questions: false
        }
    );
    assert_eq!(
        ObservationInterests::questions(),
        ObservationInterests {
            conversation: false,
            recent_page: None,
            questions: true
        }
    );
    assert!(ObservationInterests::both().conversation);
    assert!(ObservationInterests::both().questions);
    assert!(ObservationInterests::both().is_empty().eq(&false));
}

#[test]
fn session_observation_ac_18_core_owned_types_need_no_wire_dto() {
    // Consumer code only names Core-owned values.
    let stamp = crate::api::QuestionStamp {
        observation_epoch: "epoch".into(),
        revision: 4,
    };
    let view = QuestionView::current(stamp.clone(), Vec::new());
    assert_eq!(view.freshness, QuestionFreshness::Current);
    assert_eq!(view.stamp, Some(stamp));
    assert!(view.batches.is_empty());
    let payload = SessionEventPayload::Questions(view);
    assert!(matches!(payload, SessionEventPayload::Questions(_)));
    let page = crate::api::QuestionPageInfo {
        batches: Vec::new(),
        next_cursor: String::new(),
        stamp: None,
        complete: true,
        encoded_bytes: 0,
    };
    assert!(page.stamp.is_none());
}

#[tokio::test]
async fn session_observation_ac_01_one_observation_carries_conversation_and_questions() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            preview_event(&peer_core, "session-1", "watch-1", "x"),
        )
        .await;
        let _ = crate::api::test_support::next_frame(&mut stream).await;
    });
    let mut observation = core
        .observe_session(&key, ObservationInterests::both(), Cancellation::new())
        .await
        .unwrap();
    let observation_id = observation.observation_id().to_owned();
    let generation = observation.generation();
    let mut reset = false;
    let mut state = false;
    let mut preview = false;
    let mut questions = false;
    for _ in 0..20 {
        let event = next_event(&mut observation).await;
        assert_eq!(event.session, key);
        assert_eq!(event.observation_id, observation_id);
        assert_eq!(event.generation, generation);
        match event.payload {
            SessionEventPayload::Conversation(ViewUpdate::Reset) => reset = true,
            SessionEventPayload::Conversation(ViewUpdate::State(_)) => state = true,
            SessionEventPayload::Conversation(ViewUpdate::Preview { text, .. }) => {
                assert_eq!(text, "x");
                preview = true;
            }
            SessionEventPayload::Questions(view)
                if view.freshness == QuestionFreshness::Current =>
            {
                questions = true
            }
            _ => {}
        }
        if reset && state && preview && questions {
            break;
        }
    }
    assert!(
        reset && state && preview && questions,
        "all facets delivered"
    );
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_02_questions_only_never_reads_history() {
    let (_dir, core, access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    access
        .host
        .lock()
        .unwrap()
        .question_pages
        .push_back(proto_page(
            1,
            "",
            true,
            vec![proto_batch("session-1", "b1")],
        ));
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        // Outlive the lease tick: this case is about a deterministic refusal,
        // not about a transport loss competing with it.
        tokio::time::sleep(Duration::from_secs(15)).await;
    });
    let mut observation = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap();
    let view = wait_question(&mut observation, |view| {
        view.freshness == QuestionFreshness::Current
    })
    .await;
    assert_eq!(view.batches.len(), 1);
    assert_eq!(view.batches[0].batch_id, "b1");
    assert_eq!(
        access.host.lock().unwrap().history_reads,
        0,
        "questions-only observation must not read history"
    );
    assert!(access.host.lock().unwrap().question_reads >= 1);
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn question_reconciliation_installs_a_valid_multi_page_collection() {
    let (_dir, core, access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    access.host.lock().unwrap().question_pages = std::collections::VecDeque::from([
        proto_page(1, "cursor-1", false, vec![proto_batch("session-1", "b1")]),
        proto_page(1, "cursor-2", false, vec![proto_batch("session-1", "b2")]),
        proto_page(1, "", true, vec![proto_batch("session-1", "b3")]),
    ]);
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        // Outlive the lease tick; the page sequence is the subject here.
        tokio::time::sleep(Duration::from_secs(15)).await;
    });
    let mut observation = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap();
    let view = wait_question(&mut observation, |view| {
        view.freshness == QuestionFreshness::Current
    })
    .await;
    assert_eq!(view.stamp.unwrap().revision, 1);
    assert_eq!(
        view.batches
            .iter()
            .map(|batch| batch.batch_id.as_str())
            .collect::<Vec<_>>(),
        ["b1", "b2", "b3"]
    );
    assert_eq!(access.host.lock().unwrap().question_reads, 3);
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn question_reconciliation_stops_at_the_collection_page_bound() {
    // A Host that keeps emitting tiny same-stamp empty pages with fresh
    // cursors must not keep one observation draining forever. The collection
    // byte budget alone allows hundreds of thousands of such pages, so the
    // reconciler needs the same page-count bound as the one-shot collection.
    let (_dir, core, access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    access.host.lock().unwrap().question_pages = (0..1030)
        .map(|index| proto_page(1, &format!("c{index}"), false, Vec::new()))
        .collect();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        // If the bound is missing, the observation reads all 1030 pages and
        // then FakeHost's default complete page; it never gets here otherwise.
        // Outlive the relaxed page-bound wait below so a slow 1025-page drain
        // is reported as the page-bound failure, not as peer transport loss.
        tokio::time::sleep(Duration::from_secs(45)).await;
    });
    let mut observation = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap();
    // This test drains 1,025 sequential pages over the fake transport; under
    // host load that can exceed the default 5s event deadline used elsewhere.
    // Allow 20s for this wait while keeping the 1,025-page assertion intact.
    let view = wait_question_within(&mut observation, Duration::from_secs(20), |view| {
        view.freshness != QuestionFreshness::Loading
    })
    .await;
    assert_eq!(
        view.freshness,
        QuestionFreshness::Unavailable,
        "the page-bound failure must not install a collection: {view:?}"
    );
    assert_eq!(
        view.error.as_deref(),
        Some("question_collection_page_bound"),
        "{view:?}"
    );
    assert_eq!(
        access.host.lock().unwrap().question_reads,
        1025,
        "the reconciler must stop on the 1025th page, leaving the rest unread"
    );
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_03_unsupported_questions_keep_conversation() {
    let (_dir, core, access, listener) = setup(true).await;
    access.host.lock().unwrap().question_descriptor = whalerein_proto::QuestionDescriptor {
        availability: whalerein_proto::QuestionAvailability::Unsupported as i32,
        unavailable_code: "questions_unsupported".into(),
        stamp: None,
    };
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            preview_event(&peer_core, "session-1", "watch-1", "still-live"),
        )
        .await;
        let _ = crate::api::test_support::next_frame(&mut stream).await;
    });
    let mut observation = core
        .observe_session(&key, ObservationInterests::both(), Cancellation::new())
        .await
        .unwrap();
    let unsupported = wait_question(&mut observation, |view| {
        view.freshness == QuestionFreshness::Unsupported
    })
    .await;
    assert_eq!(unsupported.error.as_deref(), Some("questions_unsupported"));
    let mut preview = false;
    for _ in 0..20 {
        let event = next_event(&mut observation).await;
        if let SessionEventPayload::Conversation(ViewUpdate::Preview { text, .. }) = event.payload {
            assert_eq!(text, "still-live");
            preview = true;
            break;
        }
    }
    assert!(preview, "conversation continues without question support");
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_03_unavailable_questions_are_not_empty_current() {
    let (_dir, core, access, listener) = setup(true).await;
    access.host.lock().unwrap().question_error = Some(whalerein_proto::ErrorCode::Unavailable);
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        // Outlive the lease tick: this case is about a deterministic refusal,
        // not about a transport loss competing with it.
        tokio::time::sleep(Duration::from_secs(15)).await;
    });
    let mut observation = core
        .observe_session(&key, ObservationInterests::both(), Cancellation::new())
        .await
        .unwrap();
    let view = wait_question(&mut observation, |view| {
        matches!(
            view.freshness,
            QuestionFreshness::Unavailable | QuestionFreshness::Stale
        )
    })
    .await;
    assert_ne!(view.freshness, QuestionFreshness::Current);
    assert!(view.batches.is_empty());
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_04_question_outside_history_is_discovered() {
    let (_dir, core, access, listener) = setup(false).await;
    access
        .host
        .lock()
        .unwrap()
        .question_pages
        .push_back(proto_page(1, "", true, Vec::new()));
    let key = core.session_key("session-1").await.unwrap();
    let (events, peer) = spawn_peer(listener);
    let mut observation = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap();
    let empty = wait_question(&mut observation, |view| {
        view.freshness == QuestionFreshness::Current
    })
    .await;
    assert!(empty.batches.is_empty(), "current-empty is a real result");
    assert_eq!(empty.stamp.as_ref().unwrap().revision, 1);
    {
        let mut host = access.host.lock().unwrap();
        host.question_descriptor = descriptor_with(2);
        host.question_pages.push_back(proto_page(
            2,
            "",
            true,
            vec![proto_batch("session-1", "b2")],
        ));
    }
    events
        .send(question_event(
            &core,
            "session-1",
            "watch-1",
            descriptor_with(2),
        ))
        .unwrap();
    let changed = wait_question(&mut observation, |view| {
        view.freshness == QuestionFreshness::Current && !view.batches.is_empty()
    })
    .await;
    assert_eq!(changed.batches[0].batch_id, "b2");
    assert_eq!(changed.stamp.unwrap().revision, 2);
    drop(events);
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_08_later_page_failure_keeps_the_previous_view_stale() {
    let (_dir, core, access, listener) = setup(false).await;
    access
        .host
        .lock()
        .unwrap()
        .question_pages
        .push_back(proto_page(
            1,
            "",
            true,
            vec![proto_batch("session-1", "b1")],
        ));
    let key = core.session_key("session-1").await.unwrap();
    let (events, peer) = spawn_peer(listener);
    let mut observation = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap();
    let first = wait_question(&mut observation, |view| {
        view.freshness == QuestionFreshness::Current
    })
    .await;
    assert_eq!(first.stamp.unwrap().revision, 1);
    {
        let mut host = access.host.lock().unwrap();
        host.question_descriptor = descriptor_with(2);
        // First r2 page is fine; the second page has no stamp and cannot be
        // committed, so the previous complete view must remain Stale.
        host.question_pages
            .push_back(proto_page(2, "cursor-2", false, Vec::new()));
        host.question_pages
            .push_back(whalerein_proto::QuestionPage {
                batches: vec![proto_batch("session-1", "b2")],
                next_cursor: String::new(),
                stamp: None,
                complete: true,
            });
    }
    events
        .send(question_event(
            &core,
            "session-1",
            "watch-1",
            descriptor_with(2),
        ))
        .unwrap();
    let stale = wait_question(&mut observation, |view| {
        view.freshness == QuestionFreshness::Stale
    })
    .await;
    assert_eq!(stale.stamp.unwrap().revision, 1);
    assert_eq!(stale.batches[0].batch_id, "b1");
    drop(events);
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_11_foreign_scope_never_enters_the_observation() {
    let (_dir, core, _access, listener) = setup(true).await;
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            preview_event(&peer_core, "other-session", "watch-1", "foreign"),
        )
        .await;
        publish(
            &mut stream,
            preview_event(&peer_core, "session-1", "old-watch", "old"),
        )
        .await;
        publish(
            &mut stream,
            preview_event(&peer_core, "session-1", "watch-1", "valid"),
        )
        .await;
        let _ = crate::api::test_support::next_frame(&mut stream).await;
    });
    let key = core.session_key("session-1").await.unwrap();
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut texts = Vec::new();
    for _ in 0..20 {
        let event = next_event(&mut observation).await;
        assert_eq!(event.session, key);
        if let SessionEventPayload::Conversation(ViewUpdate::Preview { text, .. }) = event.payload {
            texts.push(text);
            break;
        }
    }
    assert_eq!(texts, vec!["valid".to_owned()]);
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_17_close_releases_the_profile_lease_and_reopens() {
    let (_dir, core, _access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        let _ = crate::api::test_support::next_frame(&mut stream).await;
    });
    let mut first = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap();
    let conflict = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), "conflict");
    first.close().await;
    let second = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await;
    assert!(second.is_ok(), "a new observation proceeds after close");
    drop(second);
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_17_cancellation_stops_an_idle_observation() {
    let (_dir, core, _access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        let _ = crate::api::test_support::next_frame(&mut stream).await;
    });
    let cancellation = Cancellation::new();
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::questions(),
            cancellation.clone(),
        )
        .await
        .unwrap();
    let cancelled = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancelled.cancel();
    });
    // Drain the initial Loading view, then cancellation ends the stream.
    assert!(tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if observation.next_event().await.is_none() {
                return;
            }
        }
    })
    .await
    .is_ok());
    peer.abort();
}

#[tokio::test]
async fn session_observation_cancellation_interrupts_a_stalled_referenced_fetch() {
    let (_dir, core, access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    let object_id = "a".repeat(32);
    let (tx, peer) = spawn_peer(listener);
    let cancellation = Cancellation::new();
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::questions(),
            cancellation.clone(),
        )
        .await
        .unwrap();
    // Seal after the observation owns the current channel, so this control
    // event is admitted and reaches the referenced-object fetch.
    let mut envelope = seal(
        &core,
        SessionUpdate {
            watch_id: "watch-1".into(),
            session: Some(WireSessionKey {
                host_id: "host-1".into(),
                session_id: "session-1".into(),
            }),
            payload: None,
        },
    );
    let ciphertext = envelope.ciphertext.clone();
    envelope.ciphertext.clear();
    envelope.payload_reference = Some(PayloadReference {
        object_id: object_id.clone(),
        owner_node_id: "node-1".into(),
        ciphertext_bytes: ciphertext.len() as u64,
        sha256: crate::util::sha256(&ciphertext).to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        purpose: PayloadPurpose::Result as i32,
    });
    // The fake Access holds the object read open for longer than the whole
    // test, so only cancellation can end the observation promptly.
    access
        .host
        .lock()
        .unwrap()
        .relay_objects
        .insert(object_id, (ciphertext, 5_000));
    // Wait until the observation acknowledged its subscriptions; an unsubscribed
    // publication before that would be dropped by the raw peer.
    let connected = tokio::time::Instant::now() + Duration::from_secs(5);
    while core
        .connection_snapshot(&key.host_id)
        .map(|snapshot| snapshot.state)
        .unwrap_or(crate::runtime::ConnectionState::Disconnected)
        != crate::runtime::ConnectionState::Connected
    {
        assert!(
            tokio::time::Instant::now() < connected,
            "observation never connected"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tx.send(envelope).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while access.host.lock().unwrap().relay_object_reads == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the referenced fetch never started"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    cancellation.cancel();
    // WatchClosed/revocation and user cancellation share this select, so the
    // stalled bulk transfer is dropped instead of blocking the observation.
    assert!(
        tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if observation.next_event().await.is_none() {
                    return;
                }
            }
        })
        .await
        .is_ok(),
        "cancellation did not interrupt the stalled referenced fetch"
    );
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_27_answer_heartbeat_renews_the_original_request_only() {
    let (_dir, core, access, _listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    let page = core.read_questions(&key, "").await.unwrap();
    let batch = page.batches.into_iter().next().unwrap();
    access.host.lock().unwrap().pending_result_polls = 3;
    let handle = core
        .answer_question(
            &key,
            &batch,
            vec![QuestionAnswer {
                id: "q".into(),
                selected: vec!["A".into()],
                custom: None,
            }],
        )
        .await
        .unwrap();
    let heartbeats = access.host.lock().unwrap().heartbeats.clone();
    assert!(
        !heartbeats.is_empty(),
        "submission/acceptance and terminal waiting renew the original R"
    );
    assert!(
        heartbeats
            .iter()
            .all(|request| request == &handle.request_id),
        "renewal addresses the original answer request, not follow-up queries"
    );
    let settled = heartbeats.len();
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(
        access.host.lock().unwrap().heartbeats.len(),
        settled,
        "no detached heartbeat survives completion"
    );
}

#[test]
fn session_observation_ac_17_second_lease_for_the_same_profile_conflicts() {
    let directory = tempfile::tempdir().unwrap();
    let first = WatchLease::acquire(directory.path()).unwrap();
    let error = WatchLease::acquire(directory.path()).unwrap_err();
    assert_eq!(error.code(), "conflict");
    assert!(error.to_string().contains("another watch is active"));
    drop(first);
    // The OS lock is released immediately; a later observation can attach.
    WatchLease::acquire(directory.path()).unwrap();
}

#[tokio::test]
async fn session_observation_ac_18_terminal_error_preserves_the_fatal_code() {
    let (_dir, core, access, listener) = setup(false).await;
    // The Host advertises every capability except events, which is a fatal
    // observation failure rather than a reconnectable transport problem.
    let mut advertised = crate::pairing::default_capabilities();
    advertised
        .capabilities
        .retain(|value| *value != whalerein_proto::Capability::Events as i32);
    access.host.lock().unwrap().channel_capabilities = Some(advertised);
    core.runtime.clear_channel("host-1");
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        // Outlive the lease tick: this case is about a deterministic refusal,
        // not about a transport loss competing with it.
        tokio::time::sleep(Duration::from_secs(15)).await;
    });
    let key = core.session_key("session-1").await.unwrap();
    let mut observation = core
        .observe_session(&key, ObservationInterests::questions(), Cancellation::new())
        .await
        .unwrap();
    // Drain the initial Loading view, then the observation ends fatally.
    let ended = tokio::time::timeout(Duration::from_secs(15), async {
        while observation.next_event().await.is_some() {}
    })
    .await
    .is_ok();
    assert!(ended, "fatal failure closes the stream");
    let error = observation
        .take_terminal_error()
        .expect("fatal code is available to the adapter");
    assert_eq!(error.code(), "unsupported_capability");
    assert!(observation.take_terminal_error().is_none(), "take once");
    peer.abort();
}

#[tokio::test]
async fn a_host_connection_reports_connected_without_any_session() {
    // The app-level probe: no watch, no session, just the device transport.
    let (_dir, core, _access, listener) = setup(false).await;
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let snapshot = core.connect_host("host-1").await.unwrap();
    assert_eq!(snapshot.state, crate::runtime::ConnectionState::Connected);
    assert_eq!(snapshot.code, None);
    core.disconnect_host("host-1");
    assert_eq!(
        core.connection_snapshot("host-1")
            .map(|snapshot| snapshot.state),
        Some(crate::runtime::ConnectionState::Disconnected)
    );
    peer.abort();
}

#[tokio::test]
async fn a_deterministic_watch_failure_keeps_the_host_connection() {
    // A session-scoped refusal is not a transport outage: the Host connection
    // must still report Connected so the app can explain the session instead of
    // claiming the network is down.
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().version_check_error =
        Some(whalerein_proto::ErrorCode::PayloadTooLarge);
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(15)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(20), async {
        while observation.next_event().await.is_some() {}
    })
    .await;
    assert_eq!(
        core.connection_snapshot(&key.host_id)
            .map(|snapshot| snapshot.state),
        Some(crate::runtime::ConnectionState::Connected),
        "the Host connection outlives a session-scoped watch failure"
    );
    peer.abort();
}

#[tokio::test]
async fn session_observation_ac_25_ws_loss_reports_reconnecting() {
    use crate::runtime::ConnectionState;
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let (drop_tx, drop_rx) = tokio::sync::oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        let stream = subscribe(&listener).await;
        let _ = drop_rx.await;
        drop(stream);
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    // The watch attaches asynchronously; the connection reports Connected only
    // after the relay acknowledged its subscriptions.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while core
        .connection_snapshot(&key.host_id)
        .map(|snapshot| snapshot.state)
        .unwrap_or(ConnectionState::Disconnected)
        != ConnectionState::Connected
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the host connection never became usable"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop_tx.send(()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if core
            .connection_snapshot(&key.host_id)
            .map(|snapshot| snapshot.state)
            .unwrap_or(ConnectionState::Disconnected)
            != ConnectionState::Connected
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "WebSocket loss never changed the connection state"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    observation.close().await;
    peer.abort();
}

/// A connectivity wake must end the reconnect sleep early while leaving the
/// Host backoff counter exactly where the scheduler left it.
#[tokio::test]
async fn a_connectivity_wake_ends_the_reconnect_sleep_before_the_nominal_delay() {
    let (_dir, core, _access, _listener) = setup(false).await;
    let key = SessionKey::new("host-1", "session-1").unwrap();
    // Inflate the Host-scoped counter so the nominal wait is the 30 s cap with
    // up to 25 % downward jitter, i.e. never shorter than 22.5 s.
    for _ in 0..8 {
        let _ = core.runtime.next_reconnect_delay(&key.host_id);
    }
    let before = core.runtime.reconnect_count(&key.host_id);
    let waker = core.clone();
    let host_id = key.host_id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        // A wake, not a reset: no handshake proof and no network-restored
        // signal, so the counter must survive.
        waker.runtime.notify_connectivity(&host_id);
    });
    let started = tokio::time::Instant::now();
    // The receiver lives for the whole observation; mark the current generation
    // seen before the wait, exactly like `run_owner` does before an attempt.
    let mut connectivity = core.runtime.subscribe_connectivity(&key.host_id);
    connectivity.borrow_and_update();
    tokio::time::timeout(
        Duration::from_secs(5),
        wait_to_reconnect(&core, &key, None, &mut connectivity),
    )
    .await
    .expect("the connectivity wake must interrupt the backoff sleep");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the next attempt started well before the nominal >= 22.5 s delay"
    );
    assert_eq!(
        core.runtime.reconnect_count(&key.host_id),
        before + 1,
        "the wake scheduled no extra attempt and did not reset the counter"
    );
}

async fn drain_terminal_error(observation: &mut SessionObservation) -> CoreError {
    let ended = tokio::time::timeout(Duration::from_secs(15), async {
        while observation.next_event().await.is_some() {}
    })
    .await
    .is_ok();
    assert!(ended, "a protocol violation must end the observation");
    observation
        .take_terminal_error()
        .expect("terminal protocol/security error is available")
}

#[tokio::test]
async fn session_observation_live_preview_is_accepted_from_the_live_topic_without_ack() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let (no_ack_tx, no_ack_rx) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            delta_event(&peer_core, "session-1", "watch-1", 1, "live"),
        )
        .await;
        // Nothing in Core acknowledges, retries or publishes for a live
        // preview. Any frame here would be an unexpected publication.
        let frame = tokio::time::timeout(
            Duration::from_millis(300),
            crate::api::test_support::next_frame(&mut stream),
        )
        .await;
        let _ = no_ack_tx.send(frame.is_err());
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut preview = false;
    for _ in 0..20 {
        let event = next_event(&mut observation).await;
        if let SessionEventPayload::Conversation(ViewUpdate::Preview { text, .. }) = event.payload {
            assert_eq!(text, "live");
            preview = true;
            break;
        }
    }
    assert!(preview, "a live frame from the live topic is accepted");
    assert!(
        no_ack_rx.await.expect("peer observed the live frame"),
        "no ACK or retry is published for live delivery"
    );
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_rejects_a_live_frame_on_the_control_topic() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish_control(
            &mut stream,
            delta_event(&peer_core, "session-1", "watch-1", 1, "crossed"),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error(&mut observation).await;
    assert_eq!(error.code(), "security_error");
    assert!(
        error.to_string().contains("control event topic"),
        "the crossed live frame is rejected, not accepted through a fallback: {error}"
    );
    peer.abort();
}

#[tokio::test]
async fn session_observation_rejects_a_control_payload_on_the_live_topic() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        // A committed/control state update is control-class intent. Delivering
        // it on the live topic is a protocol violation, not a preview.
        publish(
            &mut stream,
            state_event(&peer_core, "session-1", "watch-1", 2),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error(&mut observation).await;
    assert_eq!(error.code(), "security_error");
    assert!(
        error.to_string().contains("control payload"),
        "a non-live payload on the live topic is rejected: {error}"
    );
    peer.abort();
}

#[tokio::test]
async fn session_observation_live_gap_marks_incomplete_without_failing_control() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            live_frame_event(
                &peer_core,
                "session-1",
                "watch-1",
                1,
                whalerein_proto::live_frame::Payload::Started(whalerein_proto::AttemptStarted {}),
            ),
        )
        .await;
        publish(
            &mut stream,
            delta_event(&peer_core, "session-1", "watch-1", 2, "a"),
        )
        .await;
        // Sequence 3 is lost; the next preview cannot be contiguous.
        publish(
            &mut stream,
            delta_event(&peer_core, "session-1", "watch-1", 4, "b"),
        )
        .await;
        // Control must still be delivered on the same connection after the
        // live gap: no reconnect, retry or block occurs.
        publish_control(
            &mut stream,
            state_event(&peer_core, "session-1", "watch-1", 2),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut first = false;
    let mut gap = false;
    let mut control_seen = false;
    for _ in 0..30 {
        let event = next_event(&mut observation).await;
        match event.payload {
            SessionEventPayload::Conversation(ViewUpdate::Preview {
                text, incomplete, ..
            }) if text == "a" && !incomplete => first = true,
            SessionEventPayload::Conversation(ViewUpdate::Preview {
                text, incomplete, ..
            }) if text == "b" && incomplete => gap = true,
            SessionEventPayload::Conversation(ViewUpdate::State(state)) => {
                control_seen = state.revision == 2
            }
            _ => {}
        }
        if first && gap && control_seen {
            break;
        }
    }
    assert!(first, "the contiguous preview is complete");
    assert!(gap, "a live gap marks only the preview incomplete");
    assert!(
        control_seen,
        "control delivery is unaffected by the live gap"
    );
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_committed_message_repairs_a_gapped_preview() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let cursor = core
        .sync_service()
        .unwrap()
        .cursor(&key)
        .unwrap()
        .expect("synced history cursor");
    let batch = whalerein_proto::HistoryBatch {
        from_cursor: cursor,
        to_cursor: "bookmark:repair".into(),
        batch_id: "batch-repair".into(),
        projection_id: "projection-1".into(),
        changes: vec![whalerein_proto::MessageUpsert {
            message: Some(crate::api::test_support::history_message(
                "message-repair",
                "committed",
            )),
            origin: None,
        }],
    };
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            live_frame_event(
                &peer_core,
                "session-1",
                "watch-1",
                1,
                whalerein_proto::live_frame::Payload::Started(whalerein_proto::AttemptStarted {}),
            ),
        )
        .await;
        publish(
            &mut stream,
            delta_event(&peer_core, "session-1", "watch-1", 3, "partial"),
        )
        .await;
        // The committed control message supersedes and repairs the preview.
        publish_control(
            &mut stream,
            history_event(&peer_core, "session-1", "watch-1", batch),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut gapped = false;
    let mut repaired = false;
    for _ in 0..30 {
        let event = next_event(&mut observation).await;
        match event.payload {
            SessionEventPayload::Conversation(ViewUpdate::Preview { incomplete, .. })
                if incomplete =>
            {
                gapped = true
            }
            SessionEventPayload::Conversation(ViewUpdate::Message { message, .. })
                if message.message_id == "message-repair" =>
            {
                repaired = true
            }
            _ => {}
        }
        if gapped && repaired {
            break;
        }
    }
    assert!(gapped, "the preview is incomplete after the gap");
    assert!(repaired, "the committed control message repairs the view");
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn session_observation_rejects_a_previous_relay_epoch_on_each_inbound_lane() {
    use whalerein_proto::RequestStateNotice;

    for lane in ["event", "live", "notice", "reply"] {
        let (_dir, core, _access, listener) = setup(true).await;
        let key = core.session_key("session-1").await.unwrap();
        let (send, receive) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut stream = subscribe(&listener).await;
            let (channel, payload): (String, Vec<u8>) = receive.await.unwrap();
            crate::api::test_support::deliver(&mut stream, &channel, Vec::new(), payload, false, 0)
                .await;
            std::future::pending::<()>().await;
        });
        let mut observation = core
            .observe_session(
                &key,
                ObservationInterests::conversation(),
                Cancellation::new(),
            )
            .await
            .unwrap();
        // Bootstrap queries need the socket. Wait for the watch baseline
        // before sending a frame that deliberately closes the transport.
        tokio::time::timeout(Duration::from_secs(10), async {
            while let Some(event) = observation.next_event().await {
                if matches!(
                    event.payload,
                    SessionEventPayload::Conversation(ViewUpdate::State(_))
                ) {
                    return;
                }
            }
            panic!("observation ended before its baseline");
        })
        .await
        .expect("observation baseline");
        let mut event = state_event(&core, "session-1", "watch-1", 2);
        let previous = crate::access::transport::RELAY_EPOCH_V6 - 1;
        event.relay_version = previous;
        let payload = match lane {
            "notice" => RequestStateNotice {
                relay_version: previous,
                ..Default::default()
            }
            .encode_to_vec(),
            "reply" => whalerein_proto::HostResult {
                relay_version: previous,
                ..Default::default()
            }
            .encode_to_vec(),
            _ => event.encode_to_vec(),
        };
        let channel = match lane {
            "event" => crate::access::device_event_channel(&event.host_id, &event.device_id),
            "live" => crate::access::device_live_channel(&event.host_id, &event.device_id),
            "notice" => crate::access::device_notice_channel(&event.host_id, &event.device_id),
            _ => crate::access::device_reply_channel(&event.host_id, &event.device_id),
        };
        send.send((channel, payload)).unwrap();

        let error = drain_terminal_error(&mut observation).await;
        assert_eq!(error.code(), "protocol_version_incompatible", "{lane} lane");
        peer.abort();
    }
}

#[tokio::test]
async fn ws_frames_require_valid_envelopes_and_reply_correlation() {
    use crate::access::transport::RELAY_EPOCH_V6;
    use crate::access::ws::{DeviceWsClient, WsSettings};

    let reply = whalerein_proto::HostResult {
        request_id: "query-1".into(),
        relay_version: RELAY_EPOCH_V6,
        ..Default::default()
    }
    .encode_to_vec();
    let undecodable = vec![0xff];
    for (lane, payload, correlation, refused) in [
        (
            "event",
            undecodable.clone(),
            Vec::new(),
            Some("invalid WebSocket event envelope"),
        ),
        (
            "live",
            undecodable.clone(),
            Vec::new(),
            Some("invalid WebSocket live envelope"),
        ),
        (
            "notice",
            undecodable.clone(),
            Vec::new(),
            Some("invalid WebSocket result notice"),
        ),
        (
            "reply",
            undecodable.clone(),
            Vec::new(),
            Some("invalid WebSocket query reply"),
        ),
        (
            "reply",
            reply.clone(),
            b"wrong".to_vec(),
            Some("WebSocket query reply correlation does not match its request"),
        ),
        ("reply", reply.clone(), b"query-1".to_vec(), None),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = WsSettings::parse(&format!(
            "ws://{}{}",
            listener.local_addr().unwrap(),
            whalerein_endpoint::WS_PATH
        ))
        .unwrap();
        let client = DeviceWsClient::new(settings, "host", "device", "fixture");
        let channel = crate::access::ws::device_event_channel("host", "device");
        let channel = match lane {
            "event" => channel,
            "live" => crate::access::ws::device_live_channel("host", "device"),
            "notice" => crate::access::ws::device_notice_channel("host", "device"),
            _ => crate::access::ws::device_reply_channel("host", "device"),
        };
        let deadline = crate::util::now_unix_ms() as u64 + 60_000;
        let peer = tokio::spawn(async move {
            let mut socket = subscribe(&listener).await;
            crate::api::test_support::deliver(
                &mut socket,
                &channel,
                correlation.clone(),
                payload,
                true,
                1,
            )
            .await;
            if refused.is_some() {
                // A malformed reliable frame is acknowledged and dropped. A
                // second delivery with the correct correlation and a live
                // deadline is the only one the caller may observe.
                let valid = whalerein_proto::HostResult {
                    request_id: "query-1".into(),
                    relay_version: RELAY_EPOCH_V6,
                    ..Default::default()
                }
                .encode_to_vec();
                crate::api::test_support::deliver(
                    &mut socket,
                    &crate::access::ws::device_reply_channel("host", "device"),
                    b"query-1".to_vec(),
                    valid,
                    true,
                    2,
                )
                .await;
            }
            std::future::pending::<()>().await;
        });
        let mut observed = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            client.run(
                || false,
                |_| panic!("unexpected control event"),
                |_| panic!("unexpected live event"),
                |_| panic!("unexpected request notice"),
                |reply| {
                    observed.push(reply.result.request_id.clone());
                    false
                },
                |_| {},
                None,
            ),
        )
        .await
        .expect("WebSocket test peer did not complete");

        result.expect("one bad frame must not end the connection");
        assert_eq!(
            observed,
            vec!["query-1".to_owned()],
            "only the valid reply may reach the caller"
        );
        peer.abort();
        let _ = deadline;
    }
}

#[test]
fn a_scope_denial_ends_a_watch_instead_of_reconnecting() {
    // Access answers 401/403 when the grant or enrollment is gone. Retrying
    // that answer cannot recover the watch, so it must become the terminal
    // result before the caller's deadline.
    assert!(watch_fatal(&CoreError::Api {
        code: Some(whalerein_proto::ErrorCode::Forbidden),
        message: "forbidden".into(),
    }));
    assert!(watch_fatal(&CoreError::Unauthorized));
    // An explicit authority close is terminal even when the transport is up.
    assert!(watch_fatal(&CoreError::AuthorityClosed(
        "host_removed".into()
    )));
    // A quota block ends the watch with its reset instant; reconnecting before
    // that instant would only repeat the same refusal.
    assert!(watch_fatal(&CoreError::QuotaExhausted {
        meter: Some("relay".into()),
        reset_at: Some("2030-01-02T03:04:05Z".into()),
        retry_after_ms: None,
    }));
    // A transport-shaped failure remains reconnectable.
    assert!(!watch_fatal(&CoreError::Unavailable("ws down".into())));
    assert!(!watch_fatal(&CoreError::Timeout));
}

#[test]
fn a_host_proven_missing_session_is_fatal_but_a_stale_target_is_not() {
    // A Host-proven missing Session (or the source instance that owns it) is
    // deterministic; rebuilding the transport cannot make it reappear.
    assert!(watch_fatal(&CoreError::Host {
        code: Some(whalerein_proto::ErrorCode::NotFound),
        message: "rejected".into(),
    }));
    // A newer source incarnation reports a stale target or busy source as
    // conflict; reconnecting can resolve it.
    for code in [
        whalerein_proto::ErrorCode::Conflict,
        whalerein_proto::ErrorCode::Expired,
        whalerein_proto::ErrorCode::Internal,
    ] {
        assert!(
            !watch_fatal(&CoreError::Host {
                code: Some(code),
                message: "failed".into(),
            }),
            "{code:?} must stay reconnectable"
        );
    }
}

#[test]
fn preserves_host_channel_separates_host_application_errors_from_transport_losses() {
    for code in [
        Some(whalerein_proto::ErrorCode::Internal),
        Some(whalerein_proto::ErrorCode::Conflict),
        Some(whalerein_proto::ErrorCode::Expired),
        Some(whalerein_proto::ErrorCode::Unavailable),
        Some(whalerein_proto::ErrorCode::InstanceUnavailable),
        Some(whalerein_proto::ErrorCode::RateLimited),
        Some(whalerein_proto::ErrorCode::SnapshotRequired),
        None,
    ] {
        assert!(
            preserves_host_channel(&CoreError::Host {
                code,
                message: "host error".into(),
            }),
            "{code:?} arrived over a healthy channel and must preserve it"
        );
    }
    for error in [
        CoreError::Host {
            code: Some(whalerein_proto::ErrorCode::ChannelReplaced),
            message: "replaced".into(),
        },
        CoreError::Host {
            code: Some(whalerein_proto::ErrorCode::Unauthorized),
            message: "unauthorized".into(),
        },
        CoreError::ChannelMismatch,
        CoreError::Unavailable("ws down".into()),
        CoreError::Timeout,
    ] {
        assert!(
            !preserves_host_channel(&error),
            "{error:?} must rebuild the host channel"
        );
    }
}

#[tokio::test]
async fn a_host_internal_watch_start_failure_preserves_the_channel_and_escalates_backoff() {
    let (_dir, core, access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(15)).await;
    });
    let initial_handshakes = access.host.lock().unwrap().channel_handshake_steps;
    let initial_queries = access.host.lock().unwrap().query_attempts;

    access.host.lock().unwrap().watch_start_error = Some(whalerein_proto::ErrorCode::Internal);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();

    // Wait for two failed watch_session attempts and the escalation each one
    // records. The attempt counter moves as a new watch starts, while the
    // reconnect counter moves when the failure settles, so a loaded runner can
    // see the second attempt before its escalation is observable.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while access.host.lock().unwrap().query_attempts < initial_queries + 2
        || core.runtime.reconnect_count("host-1") < 2
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "watch_session did not retry and escalate after host internal failure"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert_eq!(
        access.host.lock().unwrap().channel_handshake_steps,
        initial_handshakes,
        "a host internal watch failure must not tear down and re-handshake the channel"
    );
    assert_ne!(
        core.runtime.state("host-1"),
        ConnectionState::Reconnecting,
        "a session watch internal error must not mark the healthy host reconnecting"
    );
    assert!(
        core.runtime.reconnect_count("host-1") >= 2,
        "backoff must escalate across repeated host internal failures instead of resetting, got {}",
        core.runtime.reconnect_count("host-1")
    );

    // Once the transient Host error clears, the existing channel attaches and
    // clears the backoff counter.
    access.host.lock().unwrap().watch_start_error = None;
    let attached = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(event) = observation.next_event().await {
            if matches!(
                event.payload,
                SessionEventPayload::Conversation(ViewUpdate::State(_))
            ) {
                return true;
            }
        }
        false
    })
    .await
    .expect("observation should attach once watch_start_error clears");
    assert!(attached, "watch must emit baseline state after recovery");
    assert_eq!(
        access.host.lock().unwrap().channel_handshake_steps,
        initial_handshakes,
        "recovery must reuse the preserved channel without extra handshakes"
    );
    assert_eq!(
        core.runtime.reconnect_count("host-1"),
        0,
        "successful watch attachment must clear the accumulated backoff"
    );

    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn a_watch_start_not_found_ends_the_observation_instead_of_reconnecting() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: Arc::new(MemorySecretStore::new()),
    })
    .unwrap();
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().watch_start_error = Some(whalerein_proto::ErrorCode::NotFound);
    let key = core.session_key("session-1").await.unwrap();
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while observation.next_event().await.is_some() {}
    })
    .await
    .is_ok();
    assert!(
        ended,
        "a Host-proven missing Session must close the observation"
    );
    let error = observation
        .take_terminal_error()
        .expect("the not_found cause is available to the adapter");
    assert_eq!(error.code(), "not_found");
    assert_eq!(error.action(), "refresh");
    let attempts = access.host.lock().unwrap().query_attempts;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        access.host.lock().unwrap().query_attempts,
        attempts,
        "a terminal not_found must not reconnect"
    );
}

#[tokio::test]
async fn a_deterministic_lease_failure_ends_the_watch_instead_of_reconnecting() {
    // An oversized or malformed renewal is guaranteed to fail again. The watch
    // must report the real cause once, not loop through reconnects that look
    // like a network problem.
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().version_check_error =
        Some(whalerein_proto::ErrorCode::PayloadTooLarge);
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        // Outlive the lease tick: this case is about a deterministic refusal,
        // not about a transport loss competing with it.
        tokio::time::sleep(Duration::from_secs(15)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let handshakes = access.host.lock().unwrap().channel_handshake_steps;
    // The first lease tick fires five seconds after the watch is ready.
    let ended = tokio::time::timeout(Duration::from_secs(20), async {
        while observation.next_event().await.is_some() {}
    })
    .await
    .is_ok();
    assert!(
        ended,
        "a deterministic lease failure closes the observation"
    );
    let error = observation
        .take_terminal_error()
        .expect("the deterministic cause is available");
    assert_eq!(error.code(), "payload_too_large");
    assert_eq!(
        access.host.lock().unwrap().channel_handshake_steps,
        handshakes,
        "a deterministic lease failure must not rebuild the connection"
    );
    peer.abort();
}

#[tokio::test]
async fn a_transient_lease_failure_keeps_the_stream_open() {
    // A failed renewal changes nothing while the lease still has room: the
    // same connection retries on the next tick.
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().version_check_error = Some(whalerein_proto::ErrorCode::Unavailable);
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(8)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let handshakes = access.host.lock().unwrap().channel_handshake_steps;
    // The first tick is a transient failure; the observation stays open and
    // the connection stays connected instead of reconnecting.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        core.connection_snapshot(&key.host_id)
            .map(|snapshot| snapshot.state)
            .unwrap_or(ConnectionState::Disconnected),
        crate::runtime::ConnectionState::Connected,
        "a transient renewal failure must not mark the host as reconnecting"
    );
    assert_eq!(
        access.host.lock().unwrap().channel_handshake_steps,
        handshakes,
        "a transient renewal failure must not rebuild the connection"
    );
    observation.close().await;
    peer.abort();
}

// ---------------------------------------------------------------------------
// Approvals reliability and lease-refusal classification (CORE-1 / CORE-2)
// ---------------------------------------------------------------------------

fn pending_approval(approval_id: &str) -> whalerein_proto::Approval {
    whalerein_proto::Approval {
        approval_id: approval_id.into(),
        session_id: "session-1".into(),
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run a command".into(),
        digest: vec![7u8; 32],
        version: 1,
        expires_at_unix_ms: 9_000_000_000_000,
        state: whalerein_proto::ApprovalState::Pending as i32,
        decision: whalerein_proto::ApprovalDecision::Unspecified as i32,
        ..Default::default()
    }
}

/// A transient failure of the per-state approvals query must not present an
/// empty pending set for a session whose approval the viewer already saw. The
/// state-event path keeps the last emitted approvals and retries the bounded
/// read on the next lease tick instead of publishing an empty list for a
/// revision the lease marker has already passed.
#[tokio::test]
async fn a_transient_approvals_read_failure_keeps_visible_pending_approvals() {
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().approvals = vec![pending_approval("approval-1")];
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel();
    let mut go_tx = Some(go_tx);
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        let _ = go_rx.await;
        // A normal transition event with a newer revision: Core reads the
        // pending approvals through ApprovalList when it applies it.
        publish_control(
            &mut stream,
            state_event(&peer_core, "session-1", "watch-1", 2),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(3)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut baseline = None;
    for _ in 0..10 {
        if let SessionEventPayload::Conversation(ViewUpdate::State(state)) =
            next_event(&mut observation).await.payload
        {
            baseline = Some(state.approvals.len());
            break;
        }
    }
    assert_eq!(
        baseline,
        Some(1),
        "the watch baseline exposes the pending approval read from the Host"
    );
    // The next bounded approvals read fails transiently (a network blip), while
    // the Host delivers a newer state revision.
    access.host.lock().unwrap().query_error_once = Some(whalerein_proto::ErrorCode::Unavailable);
    let _ = go_tx.take().expect("go sender").send(());
    let mut delivered = None;
    for _ in 0..10 {
        if let SessionEventPayload::Conversation(ViewUpdate::State(state)) =
            next_event(&mut observation).await.payload
        {
            if state.revision == 2 {
                delivered = Some(state.approvals.len());
                break;
            }
        }
    }
    assert_eq!(
        delivered,
        Some(1),
        "a failed approvals read must not erase the pending approval the viewer must answer"
    );
    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn transient_initial_approvals_failure_on_attach_recovers_on_lease_tick() {
    let (_dir, core, access, listener) = setup(false).await;
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![pending_approval("approval-1")];
        host.approval_list_error_once = Some(whalerein_proto::ErrorCode::Unavailable);
    }
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    // Wait for the initial baseline (with 0 approvals because the initial fetch failed),
    // then wait for the 5s lease tick to retry fetch_approvals and deliver the approval.
    let recovered = tokio::time::timeout(Duration::from_secs(7), async {
        loop {
            let Some(event) = observation.events.recv().await else {
                return false;
            };
            if let SessionEventPayload::Conversation(ViewUpdate::State(state)) = event.payload {
                if state.approvals.len() == 1 {
                    return true;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        recovered,
        "a transient ListApprovals failure during watch attach must mark approvals stale and recover on lease tick"
    );
    observation.close().await;
    peer.abort();
}

/// WIRE.md says a deterministic refusal ends the observation with its own code
/// instead of reconnecting. A Host that does not know the renewal payload
/// rejects it with `invalid_argument` ("RequestPayload carries no known payload
/// variant"), which is a `fix_input` code and therefore terminal. An earlier
/// classifier matched the non-existent code string `invalid_input`, so this
/// refusal was retried until the caller's deadline hid the real cause.
#[tokio::test]
async fn a_malformed_lease_refusal_ends_the_watch_with_its_real_code() {
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().version_check_error =
        Some(whalerein_proto::ErrorCode::InvalidArgument);
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        // Hold the subscription so the retry loop stays on a live connection.
        tokio::time::sleep(Duration::from_secs(25)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    // The first lease tick fires five seconds after attach, so three ticks fit
    // in this window when the refusal is (wrongly) treated as transient.
    let ended = tokio::time::timeout(Duration::from_secs(12), async {
        while observation.next_event().await.is_some() {}
    })
    .await
    .is_ok();
    assert!(
        ended,
        "a deterministic invalid_argument refusal must end the observation with its real code"
    );
    assert_eq!(
        observation
            .take_terminal_error()
            .expect("the deterministic cause is available")
            .code(),
        "invalid_argument"
    );
    peer.abort();
}

fn history_rows(count: usize) -> Vec<whalerein_proto::ConversationMessage> {
    (1..=count)
        .map(|index| crate::api::test_support::history_message(&format!("row-{index}"), "fixture"))
        .collect()
}

fn history_position(index: usize) -> String {
    format!("position:{index}")
}

fn set_source_history(access: &FakeAccess, count: usize) {
    let mut host = access.host.lock().unwrap();
    host.history_messages = history_rows(count);
    host.history_positions = (0..=count)
        .map(|index| (history_position(index), index))
        .collect();
    host.history_cut = history_position(count);
}

async fn setup_paged_observation() -> (tempfile::TempDir, Core, FakeAccess, SessionKey) {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: Arc::new(MemorySecretStore::new()),
    })
    .unwrap();
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // The FakeRelay gates the reply lane while still delivering control
    // notifications and other query replies.
    core.use_ws_queries();
    core.sessions("host-1").await.unwrap();
    let key = SessionKey::new("host-1", "session-1").unwrap();
    (dir, core, access, key)
}

fn publish_committed(core: &Core, access: &FakeAccess, index: usize) {
    let batch = whalerein_proto::HistoryBatch {
        from_cursor: history_position(index - 1),
        to_cursor: history_position(index),
        batch_id: format!("batch-{index}"),
        projection_id: "projection-1".into(),
        changes: vec![whalerein_proto::MessageUpsert {
            message: Some(crate::api::test_support::history_message(
                &format!("row-{index}"),
                "fixture",
            )),
            origin: None,
        }],
    };
    access
        .ws
        .publish_event(&history_event(core, "session-1", "watch-1", batch));
}

async fn next_history_snapshot(
    observation: &mut SessionObservation,
) -> crate::api::HistorySnapshot {
    loop {
        match next_event(observation).await.payload {
            SessionEventPayload::HistorySnapshot(snapshot) => return snapshot,
            SessionEventPayload::HistoryUnavailable { code } => {
                panic!("history unavailable: {code}")
            }
            _ => {}
        }
    }
}

fn snapshot_ids(snapshot: &crate::api::HistorySnapshot) -> Vec<&str> {
    snapshot
        .page
        .messages
        .iter()
        .map(|message| message.message_id.as_str())
        .collect()
}

async fn wait_history_request(started: tokio::sync::oneshot::Receiver<()>, access: &FakeAccess) {
    match tokio::time::timeout(Duration::from_secs(5), started).await {
        Ok(Ok(())) => {}
        outcome => {
            let host = access.host.lock().unwrap();
            panic!(
                "pinned read did not enter the gate: {outcome:?}; reads: {}; gate pending: {}",
                host.history_reads,
                host.history_reverse_gate.is_some()
            );
        }
    }
}

#[tokio::test]
async fn paged_observation_cold_cut_keeps_questions_live_and_does_not_certify_full_history() {
    use crate::api::test_support::HistoryReadGate;
    use crate::history::{HistoryPageRequest, HistorySource};
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    let (entered, request_entered) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    access.host.lock().unwrap().history_reverse_gate = Some(HistoryReadGate {
        entered,
        release: held,
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(1, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    wait_history_request(request_entered, &access).await;
    let mut running_state = false;
    let mut question_ready = false;
    while !running_state || !question_ready {
        match next_event(&mut observation).await.payload {
            SessionEventPayload::HistorySnapshot(_)
            | SessionEventPayload::HistoryUnavailable { .. } => {
                panic!("cold history was not pending while holding its response");
            }
            SessionEventPayload::Conversation(ViewUpdate::State(_)) => running_state = true,
            SessionEventPayload::Questions(view)
                if view.freshness == QuestionFreshness::Current =>
            {
                question_ready = true;
            }
            _ => {}
        }
    }
    // Queue the pre-cut replay and a post-cut commit ahead of the Questions
    // marker. Receipt of that facet confirms the watch processed both events
    // while the reverse reply was still held.
    set_source_history(&access, 3);
    publish_committed(&core, &access, 2);
    publish_committed(&core, &access, 3);

    let newer = descriptor_with(2);
    {
        let mut host = access.host.lock().unwrap();
        host.question_descriptor = newer.clone();
        host.question_pages.push_back(proto_page(
            2,
            "",
            true,
            vec![proto_batch("session-1", "revision-2")],
        ));
    }
    access
        .ws
        .publish_event(&question_event(&core, "session-1", "watch-1", newer));
    let questions = loop {
        match next_event(&mut observation).await.payload {
            SessionEventPayload::Questions(view)
                if view.stamp.as_ref().is_some_and(|stamp| stamp.revision == 2)
                    && view.freshness == QuestionFreshness::Current =>
            {
                break view
            }
            SessionEventPayload::HistorySnapshot(_)
            | SessionEventPayload::HistoryUnavailable { .. }
            | SessionEventPayload::Conversation(ViewUpdate::Message { .. }) => {
                panic!("history escaped the held baseline");
            }
            _ => {}
        }
    };
    assert_eq!(questions.batches[0].batch_id, "revision-2");

    release.send(()).unwrap();

    let first = next_history_snapshot(&mut observation).await;
    assert_eq!(first.page.source, HistorySource::Online);
    assert_eq!(snapshot_ids(&first), ["row-2"]);
    let continuation = first.page.continuation.clone().expect("older cut");
    loop {
        match next_event(&mut observation).await.payload {
            SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) => {
                assert_eq!(message.message_id, "row-3");
                break;
            }
            SessionEventPayload::HistorySnapshot(_) => panic!("unexpected replacement"),
            _ => {}
        }
    }
    let older = core
        .history_page(&HistoryPageRequest::new(key.clone()).continuation(continuation))
        .await
        .unwrap();
    assert_eq!(
        older
            .messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect::<Vec<_>>(),
        ["row-1"]
    );
    assert!(older.complete);

    // Deliver an actual reconnect after a committed event is lost. Recovery
    // uses an incremental read, leaving the established reverse cut alone.
    set_source_history(&access, 4);
    let reads_before_reconnect = access.host.lock().unwrap().history_reads;
    core.disconnect_host(&key.host_id);
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match observation
                .next_event()
                .await
                .expect("observation ended during reconnect")
                .payload
            {
                SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) => {
                    assert_eq!(message.message_id, "row-4");
                    break;
                }
                SessionEventPayload::HistorySnapshot(_) => {
                    panic!("continuous reconnect replaced the window")
                }
                SessionEventPayload::HistoryUnavailable { code } => {
                    panic!("connection interruption invalidated readable history: {code}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("idle observation did not recover before its lease check");
    assert_eq!(
        access.host.lock().unwrap().history_reads,
        reads_before_reconnect + 1,
        "continuous reconnect reads only the missing forward range"
    );
    observation.close().await;

    let cache = core.cache().unwrap();
    assert!(cache.history_view(&key).unwrap().is_none());
    let recent = cache.recent_history(&key).unwrap().unwrap();
    assert_eq!(recent.cut_cursor, history_position(4));
    assert_eq!(
        recent.batch.unwrap().changes[0]
            .message
            .as_ref()
            .unwrap()
            .message_id,
        "row-4"
    );

    // Exercise the normal cache-matching sync path on the same Core. With
    // only recent coverage it must build the complete prefix from scratch.
    core.sync_conversation(
        &key,
        &mut Conversation::default(),
        false,
        false,
        "projection-1",
        &mut crate::api::core::watch::AcceptAll,
    )
    .await
    .unwrap();
    assert_eq!(
        cache.history_message_ids(&key).unwrap(),
        ["row-1", "row-2", "row-3", "row-4"]
    );
}

#[tokio::test]
async fn paged_watch_recovers_only_the_tail_after_an_overlapping_reconnect_snapshot() {
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(4, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let first = next_history_snapshot(&mut observation).await;
    assert_eq!(snapshot_ids(&first), ["row-1", "row-2"]);

    // The Source can no longer repair from the old cursor. Its new page
    // still contains the visible tail and proves which messages followed it.
    set_source_history(&access, 4);
    access.host.lock().unwrap().history_forward_error =
        Some(whalerein_proto::ErrorCode::SnapshotRequired);
    core.disconnect_host(&key.host_id);
    let mut messages = Vec::new();
    loop {
        match next_event(&mut observation).await.payload {
            SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) => {
                messages.push(message.message_id);
            }
            SessionEventPayload::HistorySnapshot(snapshot) => {
                assert_eq!(
                    snapshot_ids(&snapshot),
                    ["row-1", "row-2", "row-3", "row-4"]
                );
                break;
            }
            _ => {}
        }
    }
    assert_eq!(messages, ["row-3", "row-4"]);
    observation.close().await;
}

#[tokio::test]
async fn an_unexpected_history_repair_payload_ends_the_observation_as_a_protocol_error() {
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(4, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let first = next_history_snapshot(&mut observation).await;
    assert_eq!(snapshot_ids(&first), ["row-1", "row-2"]);

    // Reconnect with a new head so the observation issues a forward repair
    // read; the Host answers that read with an unrelated payload variant. The
    // failure must surface as a protocol mismatch, not fall back to a
    // replacement snapshot as a transient security failure would.
    set_source_history(&access, 3);
    access.host.lock().unwrap().history_forward_wrong_payload = true;
    core.disconnect_host(&key.host_id);
    let outcome = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match observation.next_event().await {
                Some(event) => match event.payload {
                    SessionEventPayload::HistorySnapshot(snapshot) => {
                        return Err(format!(
                            "repair fallback delivered {:?} instead of a protocol mismatch",
                            snapshot_ids(&snapshot)
                        ));
                    }
                    SessionEventPayload::HistoryUnavailable { code } => {
                        return Ok(code);
                    }
                    _ => {}
                },
                None => return Err("observation ended without a history disposition".into()),
            }
        }
    })
    .await
    .expect("observation did not settle");
    assert_eq!(
        outcome,
        Ok("protocol_version_incompatible".to_owned()),
        "an unexpected repair payload must surface as an upgrade problem"
    );
    observation.close().await;
}

async fn pump_until_attach_state(
    observation: &mut SessionObservation,
    store: &mut crate::app_state::TestConversationStore,
) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = next_event(observation).await;
            let _ = store.apply_event(&event);
            if matches!(
                event.payload,
                SessionEventPayload::Conversation(ViewUpdate::State(_))
            ) {
                return;
            }
        }
    })
    .await
    .expect("observation emitted no attach State baseline");
}

async fn pump_until_history_unavailable(
    observation: &mut SessionObservation,
    store: &mut crate::app_state::TestConversationStore,
    expected: &str,
) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let event = next_event(observation).await;
            let _ = store.apply_event(&event);
            if let SessionEventPayload::HistoryUnavailable { code } = &event.payload {
                assert_eq!(code, expected, "unexpected history unavailability");
                return;
            }
        }
    })
    .await
    .expect("observation emitted no HistoryUnavailable");
}

/// Two consecutive attach -> live State -> drop-before-history cycles must
/// report the second identical interruption again. Otherwise the conversation
/// store, whose live State cleared the first transport error, is left Live and
/// Ready with an empty timeline while the watch is actually reconnecting.
#[tokio::test]
async fn repeated_observation_interruptions_rearm_history_unavailable_after_live_state() {
    use crate::api::test_support::HistoryReadGate;
    use crate::app_state::{ConversationAvailability, SessionRef, TestConversationStore};
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    let (entered1, request_entered1) = tokio::sync::oneshot::channel();
    let (release1, held1) = tokio::sync::oneshot::channel();
    access.host.lock().unwrap().history_reverse_gate = Some(HistoryReadGate {
        entered: entered1,
        release: held1,
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(2, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut store = TestConversationStore::default();
    store.open(&SessionRef::new("host-1", "session-1"));

    // First attach: baseline State is delivered while its history read is held.
    pump_until_attach_state(&mut observation, &mut store).await;
    wait_history_request(request_entered1, &access).await;

    // A projection move forces End::Reconnect before the baseline can install.
    let (entered2, request_entered2) = tokio::sync::oneshot::channel();
    let (release2, held2) = tokio::sync::oneshot::channel();
    {
        let mut host = access.host.lock().unwrap();
        host.history_reverse_gate = Some(HistoryReadGate {
            entered: entered2,
            release: held2,
        });
        host.history_watch_projection = Some("projection-2".into());
        host.history_projection = "projection-2".into();
    }
    access.ws.publish_event(&state_event_with_projection(
        &core,
        "session-1",
        "watch-1",
        2,
        "projection-2",
    ));
    pump_until_history_unavailable(&mut observation, &mut store, "observation_interrupted").await;
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::HostOffline
    );

    // Second attach: its live State baseline clears the store's transport error.
    pump_until_attach_state(&mut observation, &mut store).await;
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::Live
    );
    assert!(store.snapshot().timeline.is_empty());
    wait_history_request(request_entered2, &access).await;

    // A second identical interruption must be reported again; before the fix
    // the dedupe suppresses it and the store stays Live with no error.
    {
        let mut host = access.host.lock().unwrap();
        host.history_watch_projection = Some("projection-3".into());
        host.history_projection = "projection-3".into();
    }
    access.ws.publish_event(&state_event_with_projection(
        &core,
        "session-1",
        "watch-1",
        3,
        "projection-3",
    ));
    pump_until_history_unavailable(&mut observation, &mut store, "observation_interrupted").await;
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.availability,
        ConversationAvailability::HostOffline,
        "the repeated interruption must not leave the conversation Live"
    );
    assert!(
        snapshot.error.is_some(),
        "the repeated interruption must remain visible"
    );
    assert!(snapshot.history.error.is_some());
    assert!(snapshot.timeline.is_empty());
    drop((release1, release2));
    observation.close().await;
}

/// The same re-arm applies to the `host_offline` group: after an initial
/// host_offline failure, a successful reconnect emits its live State baseline
/// and clears the store error. The next history read failing with the same
/// host_offline code must be reported again.
#[tokio::test]
async fn host_offline_history_failure_is_reported_again_after_reconnect_state() {
    use crate::app_state::{ConversationAvailability, SessionRef, TestConversationStore};
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    {
        let mut host = access.host.lock().unwrap();
        host.host_online = false;
        host.pure_host_offline_reply = true;
    }
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(2, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut store = TestConversationStore::default();
    store.open(&SessionRef::new("host-1", "session-1"));

    // Initial attach cannot load history while the Host is offline.
    pump_until_history_unavailable(&mut observation, &mut store, "host_offline").await;
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::HostOffline
    );

    // The Host returns and the next attach emits its live State baseline; its
    // history read then fails with the same host_offline code.
    {
        let mut host = access.host.lock().unwrap();
        host.host_online = true;
        host.history_offline_once = true;
    }
    pump_until_attach_state(&mut observation, &mut store).await;
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::Live
    );

    pump_until_history_unavailable(&mut observation, &mut store, "host_offline").await;
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.availability,
        ConversationAvailability::HostOffline,
        "the repeated host_offline must not leave the conversation Live"
    );
    assert!(
        snapshot.error.is_some(),
        "the repeated host_offline must remain visible"
    );
    assert!(snapshot.timeline.is_empty());
    observation.close().await;
}

#[tokio::test]
async fn retained_history_failure_is_not_reemitted_after_live_state() {
    use crate::app_state::{ConversationAvailability, SessionRef, TestConversationStore};
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 1);
    access.host.lock().unwrap().history_reverse_error =
        Some(whalerein_proto::ErrorCode::Unavailable);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(1, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut store = TestConversationStore::default();
    store.open(&SessionRef::new("host-1", "session-1"));

    pump_until_history_unavailable(&mut observation, &mut store, "unavailable").await;
    let failed = store.snapshot();
    assert_eq!(failed.status, crate::LoadStatus::Failed);
    assert_eq!(
        failed.history.error.expect("history error").code,
        crate::ErrorCode::Unavailable
    );

    // A live State update proves the watch is attached, but the store retains
    // the baseline history failure for a non-transport code. The observation
    // retries the history read and sees the same failure again.
    let reads_before_live = access.host.lock().unwrap().history_reads;
    access.ws.publish_event(&state_event_with_projection(
        &core,
        "session-1",
        "watch-1",
        2,
        "projection-1",
    ));
    pump_until_attach_state(&mut observation, &mut store).await;
    let after_state = store.snapshot();
    assert_eq!(
        after_state.status,
        crate::LoadStatus::Failed,
        "a live State must not clear a retained baseline history failure"
    );
    assert_eq!(
        after_state.availability,
        ConversationAvailability::AgentOffline
    );
    assert!(after_state.error.is_some());
    assert_eq!(
        after_state
            .history
            .error
            .expect("retained history error")
            .code,
        crate::ErrorCode::Unavailable
    );

    // The retried read reports the same retained code. It must stay deduped;
    // only transport-recoverable failures re-emit after live recovery.
    // The next lease tick triggers the retried history read (5s interval).
    let duplicate = tokio::time::timeout(Duration::from_millis(7_000), async {
        loop {
            let Some(event) = observation.next_event().await else {
                return;
            };
            if matches!(
                &event.payload,
                SessionEventPayload::HistoryUnavailable { code } if code == "unavailable"
            ) {
                return;
            }
        }
    })
    .await;
    assert!(
        duplicate.is_err(),
        "a retained baseline failure must not re-emit after a live State update"
    );
    let reads_after = access.host.lock().unwrap().history_reads;
    assert!(
        reads_after > reads_before_live,
        "the live State must actually retry the retained history read (before={reads_before_live}, after={reads_after})"
    );
    observation.close().await;
}

#[tokio::test]
async fn cached_history_retained_failure_rearms_after_live_state() {
    use crate::app_state::{ConversationAvailability, SessionRef, TestConversationStore};
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 1);
    // Populate the local cache first; the cache baseline is installed before the
    // online history read fails with a retained (non-transport) code.
    core.sync_session(&key).await.unwrap();
    access.host.lock().unwrap().history_reverse_error = Some(whalerein_proto::ErrorCode::Conflict);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(1, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut store = TestConversationStore::default();
    store.open(&SessionRef::new("host-1", "session-1"));

    let mut cached = false;
    loop {
        let event = next_event(&mut observation).await;
        let _ = store.apply_event(&event);
        match &event.payload {
            SessionEventPayload::HistorySnapshot(snapshot)
                if matches!(snapshot.page.source, crate::history::HistorySource::Cache) =>
            {
                cached = true;
            }
            SessionEventPayload::HistoryUnavailable { code } => {
                assert_eq!(code, "conflict");
                break;
            }
            _ => {}
        }
    }
    assert!(
        cached,
        "the cache baseline must be installed before the retained failure"
    );
    let failed = store.snapshot();
    assert_eq!(failed.status, crate::LoadStatus::Ready);
    assert!(failed.history.cached);
    assert!(!failed.timeline.is_empty());
    assert_eq!(failed.availability, ConversationAvailability::AgentOffline);
    assert!(failed.error.is_some());

    // A live State clears the store's availability error while the cached
    // timeline remains visible.
    access.ws.publish_event(&state_event_with_projection(
        &core,
        "session-1",
        "watch-1",
        2,
        "projection-1",
    ));
    loop {
        let event = next_event(&mut observation).await;
        let _ = store.apply_event(&event);
        if let SessionEventPayload::Conversation(ViewUpdate::State(state)) = &event.payload {
            if state.revision >= 2 {
                break;
            }
        }
    }
    let live = store.snapshot();
    assert_eq!(live.availability, ConversationAvailability::Live);
    assert!(live.error.is_none());
    assert!(live.history.cached);
    assert!(!live.timeline.is_empty());

    // The next failed read repeats the retained code. Because the cached
    // timeline was cleared by the live State, the failure must be reported
    // again; suppressing it would leave Live/Ready with a stale cache.
    let reemitted = tokio::time::timeout(Duration::from_millis(7_000), async {
        loop {
            let Some(event) = observation.next_event().await else {
                return false;
            };
            let _ = store.apply_event(&event);
            if matches!(
                &event.payload,
                SessionEventPayload::HistoryUnavailable { code } if code == "conflict"
            ) {
                return true;
            }
        }
    })
    .await;
    assert_eq!(
        reemitted,
        Ok(true),
        "a cached-history retained failure must re-emit after live recovery"
    );
    let again = store.snapshot();
    assert_eq!(again.availability, ConversationAvailability::AgentOffline);
    assert!(again.error.is_some());
    assert!(again.history.cached);
    assert!(!again.timeline.is_empty());
    observation.close().await;
}

#[tokio::test]
async fn current_questions_mark_live_recovery_for_history_rearm() {
    let (events, _received) = tokio::sync::mpsc::channel(4);
    let key = SessionKey::new("host-1", "session-1").unwrap();
    let recovery = LiveRecovery::new();
    let current = QuestionView::current(
        crate::api::QuestionStamp {
            observation_epoch: "e".into(),
            revision: 1,
        },
        Vec::new(),
    );
    assert!(
        emit_question(&events, &key, "obs", 1, current, &recovery).await,
        "current question view must be delivered"
    );
    assert!(
        recovery.take(),
        "a Current question view can recover the store and must re-arm history reporting"
    );

    let recovery = LiveRecovery::new();
    assert!(emit_question(&events, &key, "obs", 1, QuestionView::loading(), &recovery).await);
    assert!(
        !recovery.take(),
        "a Loading question view does not prove attachment and must not re-arm"
    );
}

#[tokio::test]
async fn paged_watch_delivers_messages_after_an_empty_reconnect_snapshot() {
    let (_dir, core, access, key) = setup_paged_observation().await;
    // The watch attaches to an authorized session with no committed history.
    set_source_history(&access, 0);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(4, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let first = next_history_snapshot(&mut observation).await;
    assert!(snapshot_ids(&first).is_empty());
    assert!(first.page.complete);

    // Two commits happen after the initial cut. Forward repair is unavailable,
    // so the reconnect installs a replacement snapshot. With no earlier
    // message to anchor an overlap, every message in that replacement is new
    // output that the viewer has not seen.
    set_source_history(&access, 2);
    access.host.lock().unwrap().history_forward_error =
        Some(whalerein_proto::ErrorCode::SnapshotRequired);
    core.disconnect_host(&key.host_id);
    let mut messages = Vec::new();
    loop {
        match next_event(&mut observation).await.payload {
            SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) => {
                messages.push(message.message_id);
            }
            SessionEventPayload::HistorySnapshot(snapshot) => {
                assert_eq!(snapshot_ids(&snapshot), ["row-1", "row-2"]);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        messages,
        ["row-1", "row-2"],
        "a replacement after an empty window must deliver every unseen message"
    );
    observation.close().await;
}

#[tokio::test]
async fn paged_watch_delivers_unseen_tail_after_a_disjoint_reconnect_snapshot() {
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(2, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let first = next_history_snapshot(&mut observation).await;
    assert_eq!(snapshot_ids(&first), ["row-1", "row-2"]);

    // Enough commits land while disconnected that the replacement recent
    // window (two messages) no longer overlaps the old one, and forward repair
    // is refused with snapshot_required.
    set_source_history(&access, 6);
    access.host.lock().unwrap().history_forward_error =
        Some(whalerein_proto::ErrorCode::SnapshotRequired);
    core.disconnect_host(&key.host_id);
    let mut messages = Vec::new();
    let snapshot = loop {
        match next_event(&mut observation).await.payload {
            SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) => {
                messages.push(message.message_id);
            }
            SessionEventPayload::HistorySnapshot(next) => break next,
            _ => {}
        }
    };
    assert_eq!(snapshot_ids(&snapshot), ["row-5", "row-6"]);
    assert_eq!(
        messages,
        ["row-5", "row-6"],
        "a disjoint reconnect replacement must deliver every unseen message once"
    );
    observation.close().await;
}

#[tokio::test]
async fn paged_observation_retains_disjoint_cache_until_forward_proof_or_explicit_replacement() {
    use crate::api::{test_support::HistoryReadGate, HistoryContinuity};
    use crate::history::HistorySource;
    for bridge in [true, false] {
        let (_dir, core, access, key) = setup_paged_observation().await;
        set_source_history(&access, 2);
        core.sync_session(&key).await.unwrap();
        let cache = core.cache().unwrap();
        let full_view = cache.history_view(&key).unwrap();
        set_source_history(&access, 6);

        let (entered, request_entered) = tokio::sync::oneshot::channel();
        let (release, held) = tokio::sync::oneshot::channel();
        {
            let mut host = access.host.lock().unwrap();
            host.history_reverse_gate = Some(HistoryReadGate {
                entered,
                release: held,
            });
            host.history_forward_error =
                (!bridge).then_some(whalerein_proto::ErrorCode::SnapshotRequired);
        }
        let mut observation = core
            .observe_session(
                &key,
                ObservationInterests::paged_conversation(2, 256 * 1024),
                Cancellation::new(),
            )
            .await
            .unwrap();
        let warm = next_history_snapshot(&mut observation).await;
        assert_eq!(warm.page.source, HistorySource::Cache);
        assert_eq!(snapshot_ids(&warm), ["row-1", "row-2"]);
        wait_history_request(request_entered, &access).await;

        set_source_history(&access, 7);
        publish_committed(&core, &access, 7);
        release.send(()).unwrap();
        let mut merged = Vec::new();
        loop {
            match next_event(&mut observation).await.payload {
                SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) => {
                    merged.push(message.message_id)
                }
                SessionEventPayload::HistorySnapshot(snapshot) => {
                    assert_eq!(snapshot_ids(&snapshot), ["row-5", "row-6"]);
                    assert_eq!(
                        snapshot.continuity,
                        if bridge {
                            HistoryContinuity::Continuous
                        } else {
                            HistoryContinuity::Replacement
                        }
                    );
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(
            merged,
            if bridge {
                vec!["row-3", "row-4", "row-5", "row-6"]
            } else {
                Vec::new()
            }
        );
        loop {
            if let SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) =
                next_event(&mut observation).await.payload
            {
                assert_eq!(message.message_id, "row-7");
                break;
            }
        }
        // Installing the recent window and processing further live changes
        // must neither rewrite nor advance independently certified coverage.
        assert_eq!(cache.history_view(&key).unwrap(), full_view);
        assert_eq!(cache.history_message_ids(&key).unwrap(), ["row-1", "row-2"]);
        observation.close().await;
    }
}

#[tokio::test]
async fn paged_observation_explicit_read_failure_retains_cache_and_questions() {
    use crate::history::HistorySource;
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 1);
    core.sync_session(&key).await.unwrap();
    access.host.lock().unwrap().history_reverse_error =
        Some(whalerein_proto::ErrorCode::Unavailable);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(1, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let warm = next_history_snapshot(&mut observation).await;
    assert_eq!(warm.page.source, HistorySource::Cache);
    assert_eq!(snapshot_ids(&warm), ["row-1"]);
    let mut unavailable = false;
    let mut questions = false;
    while !unavailable || !questions {
        match next_event(&mut observation).await.payload {
            SessionEventPayload::HistoryUnavailable { code } => {
                assert_eq!(code, "unavailable");
                unavailable = true;
            }
            SessionEventPayload::Questions(view)
                if view.freshness == QuestionFreshness::Current =>
            {
                questions = true
            }
            SessionEventPayload::HistorySnapshot(_) => {
                panic!("failed read replaced retained history")
            }
            _ => {}
        }
    }
    observation.close().await;
}

#[tokio::test]
async fn paged_observation_recent_only_offline_cache_is_bounded_and_incomplete() {
    use crate::history::HistorySource;
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 4);
    let mut online = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(3, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let page = next_history_snapshot(&mut online).await;
    assert_eq!(page.page.source, HistorySource::Online);
    assert_eq!(snapshot_ids(&page), ["row-2", "row-3", "row-4"]);
    assert!(page.page.continuation.is_some());
    online.close().await;

    access.host.lock().unwrap().host_online = false;
    let mut offline = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(2, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let page = next_history_snapshot(&mut offline).await;
    assert_eq!(page.page.source, HistorySource::Cache);
    assert_eq!(snapshot_ids(&page), ["row-3", "row-4"]);
    assert!(!page.page.complete);
    assert!(page.page.continuation.is_none());
    assert!(core.cache().unwrap().history_view(&key).unwrap().is_none());
    offline.close().await;
}

#[tokio::test]
async fn paged_observation_source_complete_empty_is_explicit() {
    use crate::history::HistorySource;
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 0);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(5, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let page = next_history_snapshot(&mut observation).await;
    assert_eq!(page.page.source, HistorySource::Online);
    assert!(page.page.messages.is_empty());
    assert!(page.page.complete);
    assert!(page.page.continuation.is_none());
    observation.close().await;
}

#[tokio::test]
async fn paged_observation_empty_source_page_preserves_a_progressing_older_cut() {
    use crate::history::{HistoryPageRequest, HistorySource};
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    access.host.lock().unwrap().history_empty_first_page = true;
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(1, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();

    let first = next_history_snapshot(&mut observation).await;
    assert_eq!(first.page.source, HistorySource::Online);
    assert!(first.page.messages.is_empty());
    assert!(!first.page.complete);
    let continuation = first
        .page
        .continuation
        .expect("incomplete window has an older cut");
    let older = core
        .history_page(&HistoryPageRequest::new(key).continuation(continuation))
        .await
        .unwrap();
    assert_eq!(
        older
            .messages
            .iter()
            .map(|row| row.message_id.as_str())
            .collect::<Vec<_>>(),
        ["row-1"]
    );
    assert!(older.complete);
    observation.close().await;
}

#[tokio::test]
async fn paged_observation_cancellation_fences_the_held_reply_on_reopen() {
    use crate::api::test_support::HistoryReadGate;
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 1);
    let (entered, request_entered) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    access.host.lock().unwrap().history_reverse_gate = Some(HistoryReadGate {
        entered,
        release: held,
    });

    let cancellation = Cancellation::new();
    let interests = ObservationInterests::paged_conversation(1, 256 * 1024);
    let mut old = core
        .observe_session(&key, interests, cancellation.clone())
        .await
        .unwrap();
    wait_history_request(request_entered, &access).await;
    let old_generation = old.generation();
    cancellation.cancel();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), old.next_event())
            .await
            .unwrap()
            .is_none()
    );
    assert!(core
        .cache()
        .unwrap()
        .recent_history(&key)
        .unwrap()
        .is_none());

    set_source_history(&access, 2);
    let mut replacement = core
        .observe_session(&key, interests, Cancellation::new())
        .await
        .unwrap();
    assert_ne!(replacement.generation(), old_generation);
    release.send(()).unwrap();
    let page = next_history_snapshot(&mut replacement).await;
    assert_eq!(snapshot_ids(&page), ["row-2"]);
    assert!(old.next_event().await.is_none());
    replacement.close().await;
}

#[tokio::test]
async fn a_local_cache_read_failure_never_becomes_history_unavailable() {
    let (_dir, core, access, key) = setup_paged_observation().await;
    let huge = crate::api::test_support::history_message("row-huge", &"x".repeat(4096));
    {
        let mut host = access.host.lock().unwrap();
        host.history_messages = vec![huge];
        host.history_positions = (0..=1)
            .map(|index| (history_position(index), index))
            .collect();
        host.history_cut = history_position(1);
    }
    let mut seeded = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(10, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let page = next_history_snapshot(&mut seeded).await;
    assert_eq!(snapshot_ids(&page), ["row-huge"]);
    seeded.close().await;

    // The Host now has a small online message, while the cache still holds the
    // oversized row. Opening a conversation with a small page budget must
    // ignore the local cache failure and settle on the online baseline.
    set_source_history(&access, 1);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(10, 512),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let mut saw_snapshot = false;
    let result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let Some(event) = observation.next_event().await else {
                break;
            };
            match event.payload {
                SessionEventPayload::HistoryUnavailable { code } => {
                    panic!("local cache failure surfaced as history unavailable: {code}");
                }
                SessionEventPayload::HistorySnapshot(_) => {
                    saw_snapshot = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await;
    assert!(result.is_ok(), "the online history baseline did not arrive");
    assert!(saw_snapshot, "the online history baseline did not arrive");
    observation.close().await;
}

#[tokio::test]
async fn paged_observation_active_projection_rotation_replaces_and_fences_old_pages() {
    use crate::api::{test_support::HistoryReadGate, HistoryContinuity};
    use crate::history::HistoryPageRequest;
    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(1, 256 * 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let initial = next_history_snapshot(&mut observation).await;
    assert_eq!(initial.page.projection, "projection-1");
    assert_eq!(snapshot_ids(&initial), ["row-2"]);
    let old_continuation = initial.page.continuation.unwrap();

    let (entered, request_entered) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel();
    set_source_history(&access, 3);
    {
        let mut host = access.host.lock().unwrap();
        host.history_projection = "projection-2".into();
        host.history_watch_projection = Some("projection-2".into());
        host.history_reverse_gate = Some(HistoryReadGate {
            entered,
            release: held,
        });
    }
    access.ws.publish_event(&state_event_with_projection(
        &core,
        "session-1",
        "watch-1",
        2,
        "projection-2",
    ));
    wait_history_request(request_entered, &access).await;
    let retained = core.cache().unwrap().recent_history(&key).unwrap().unwrap();
    assert_eq!(retained.projection_id, "projection-1");
    assert_eq!(
        core.history_page(&HistoryPageRequest::new(key).continuation(old_continuation))
            .await
            .unwrap_err()
            .code(),
        "snapshot_required"
    );
    release.send(()).unwrap();
    let replacement = next_history_snapshot(&mut observation).await;
    assert_eq!(replacement.page.projection, "projection-2");
    assert_eq!(replacement.continuity, HistoryContinuity::Replacement);
    assert_eq!(snapshot_ids(&replacement), ["row-3"]);
    observation.close().await;
}

#[test]
fn transient_host_errors_do_not_end_an_observation() {
    assert!(transient_observation_error(&CoreError::Unavailable(
        "operation outcome is uncertain".into()
    )));
    assert!(transient_observation_error(&CoreError::Timeout));
    assert!(!transient_observation_error(&CoreError::NotFound(
        "gone".into()
    )));
}

#[test]
fn delivered_bytes_counts_rendered_text_and_reasoning_only() {
    use crate::conversation::content_block::{
        Content, NoticeContent, ReasoningContent, TextContent,
    };
    use crate::conversation::{AttemptOutcome, AttemptRef, BlockKind, ContentBlock};

    let content = |value: Content| ContentBlock {
        block_id: "block".into(),
        content: Some(value),
    };
    let message = crate::conversation::ConversationMessage {
        message_id: "message".into(),
        role: crate::conversation::MessageRole::Assistant,
        blocks: vec![
            content(Content::Text(TextContent {
                text: "hello".into(),
            })),
            content(Content::Reasoning(ReasoningContent { text: "why".into() })),
            content(Content::Notice(NoticeContent::default())),
        ],
        ..Default::default()
    };
    let update = ViewUpdate::Message {
        message,
        origin: None,
        preview_prefix: None,
    };
    assert_eq!(delivered_bytes(&update), 8);
    assert_eq!(
        delivered_bytes(&ViewUpdate::Preview {
            attempt: AttemptRef::default(),
            block_id: "block".into(),
            kind: BlockKind::Text,
            text: "four".into(),
            replace: false,
            incomplete: false,
        }),
        4
    );
    assert_eq!(
        delivered_bytes(&ViewUpdate::AttemptEnded {
            attempt: AttemptRef::default(),
            outcome: AttemptOutcome::Committed,
        }),
        0
    );
}

/// A forward history traversal requests a bounded page count. A Host page
/// containing more changes than requested violates that bound and must fail
/// with `payload_too_large` before any cache commit or cursor advance.
#[tokio::test]
async fn sync_rejects_an_over_bound_history_page_before_advancing_the_cache() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: Arc::new(MemorySecretStore::new()),
    })
    .unwrap();
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let key = SessionKey::new("host-1", "session-1").unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.history_messages = history_rows(120);
        host.history_cut = history_position(120);
    }
    let error = core
        .sync_session(&key)
        .await
        .expect_err("an over-bound page must not be accepted as a complete sync");
    assert_eq!(error.code(), "payload_too_large", "{error}");
    let cache = core.cache().unwrap();
    assert!(
        cache.history_view(&key).unwrap().is_none(),
        "an over-bound page must not install or advance a cached view"
    );
    assert!(cache.history_messages(&key).unwrap().is_empty());
}

#[tokio::test]
async fn version_check_failures_are_classified_before_a_lease_tick() {
    let (_dir, core, access, _listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    for (code, expected) in [
        (whalerein_proto::ErrorCode::Expired, "reattach"),
        (whalerein_proto::ErrorCode::NotFound, "authority_closed"),
        (whalerein_proto::ErrorCode::Forbidden, "authority_closed"),
        (whalerein_proto::ErrorCode::Unauthorized, "authority_closed"),
        (
            whalerein_proto::ErrorCode::PayloadTooLarge,
            "payload_too_large",
        ),
        (
            whalerein_proto::ErrorCode::InvalidArgument,
            "invalid_argument",
        ),
        (
            whalerein_proto::ErrorCode::UnsupportedCapability,
            "unsupported_capability",
        ),
        (
            whalerein_proto::ErrorCode::ProtocolVersionIncompatible,
            "protocol_version_incompatible",
        ),
        (whalerein_proto::ErrorCode::Unavailable, "retry"),
        (whalerein_proto::ErrorCode::Internal, "retry"),
    ] {
        access.host.lock().unwrap().version_check_error = Some(code);
        let renewal = check_versions(&core, &key, "watch-1").await;
        match (expected, renewal) {
            ("reattach", LeaseRenewal::Reattach) | ("retry", LeaseRenewal::Retry) => {}
            (expected, LeaseRenewal::Terminal(error)) => {
                assert_eq!(error.code(), expected, "{code:?}");
            }
            (expected, _) => panic!("{code:?} did not classify as {expected}"),
        }
    }

    access.host.lock().unwrap().version_check_error = None;
    let extended = check_versions(&core, &key, "watch-1").await;
    assert!(matches!(
        extended,
        LeaseRenewal::Extended(check) if check.watch_id == "watch-1"
    ));
    for checks in [
        Vec::new(),
        vec![whalerein_proto::VersionCheck {
            watch_id: "another-watch".into(),
            ..Default::default()
        }],
    ] {
        access.host.lock().unwrap().version_checks = Some(checks);
        assert!(matches!(
            check_versions(&core, &key, "watch-1").await,
            LeaseRenewal::Terminal(error) if error.code() == "authority_closed"
        ));
    }
}

#[tokio::test]
async fn an_oversized_live_commit_does_not_wipe_the_persisted_recent_window() {
    use crate::history::HistoryPageRequest;

    let (_dir, core, access, key) = setup_paged_observation().await;
    set_source_history(&access, 2);
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(10, 1024),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let initial = next_history_snapshot(&mut observation).await;
    assert_eq!(snapshot_ids(&initial), ["row-1", "row-2"]);

    // Publish one live commit whose encoded size alone exceeds the 1024-byte
    // recent-window budget.
    let oversized_batch = whalerein_proto::HistoryBatch {
        from_cursor: history_position(2),
        to_cursor: history_position(3),
        batch_id: "batch-3".into(),
        projection_id: "projection-1".into(),
        changes: vec![whalerein_proto::MessageUpsert {
            message: Some(crate::api::test_support::history_message(
                "row-3",
                &"x".repeat(4096),
            )),
            origin: None,
        }],
    };
    access.ws.publish_event(&history_event(
        &core,
        "session-1",
        "watch-1",
        oversized_batch,
    ));
    loop {
        if let SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) =
            next_event(&mut observation).await.payload
        {
            assert_eq!(message.message_id, "row-3");
            break;
        }
    }

    // Offline reads must still see the previously cached transcript rather than
    // an emptied window.
    let cached = core
        .history_page(&HistoryPageRequest::new(key.clone()).cache())
        .await
        .unwrap();
    assert_eq!(
        cached
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["row-1", "row-2"]
    );

    // A later small commit must start a fresh contiguous suffix without leaving
    // a hole between row-2 and row-4.
    publish_committed(&core, &access, 4);
    loop {
        if let SessionEventPayload::Conversation(ViewUpdate::Message { message, .. }) =
            next_event(&mut observation).await.payload
        {
            assert_eq!(message.message_id, "row-4");
            break;
        }
    }
    let cached = core
        .history_page(&HistoryPageRequest::new(key).cache())
        .await
        .unwrap();
    assert!(!cached.complete);
    assert_eq!(
        cached
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["row-4"]
    );
    observation.close().await;
}

// ---------------------------------------------------------------------------
// Wire-enum and response-payload compatibility classification (up-core-5)
// ---------------------------------------------------------------------------

async fn paired_access_only() -> (tempfile::TempDir, Core, FakeAccess) {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: Arc::new(MemorySecretStore::new()),
    })
    .unwrap();
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    (dir, core, access)
}

async fn drain_terminal_error_within(
    observation: &mut SessionObservation,
    seconds: u64,
) -> CoreError {
    let ended = tokio::time::timeout(Duration::from_secs(seconds), async {
        while observation.next_event().await.is_some() {}
    })
    .await
    .is_ok();
    assert!(ended, "a protocol violation must end the observation");
    observation
        .take_terminal_error()
        .expect("terminal protocol/security error is available")
}

fn raw_approval(approval_id: &str, session_id: &str, state: i32) -> whalerein_proto::Approval {
    whalerein_proto::Approval {
        approval_id: approval_id.into(),
        session_id: session_id.into(),
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run a command".into(),
        digest: vec![7u8; 32],
        version: 1,
        expires_at_unix_ms: 9_000_000_000_000,
        state,
        decision: whalerein_proto::ApprovalDecision::Unspecified as i32,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_unknown_live_block_kind_is_a_protocol_version_error() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            live_frame_event(
                &peer_core,
                "session-1",
                "watch-1",
                1,
                whalerein_proto::live_frame::Payload::Delta(whalerein_proto::LiveBlockDelta {
                    // A newer Host adds a block kind this build does not know.
                    kind: 99,
                    text: "newer".into(),
                }),
            ),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(3)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
    peer.abort();
}

#[tokio::test]
async fn an_unknown_live_attempt_outcome_is_a_protocol_version_error() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish(
            &mut stream,
            live_frame_event(
                &peer_core,
                "session-1",
                "watch-1",
                1,
                whalerein_proto::live_frame::Payload::Ended(whalerein_proto::AttemptEnded {
                    // A newer Host adds an outcome this build does not know.
                    outcome: 99,
                }),
            ),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(3)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
    peer.abort();
}

#[tokio::test]
async fn an_unknown_watch_run_phase_is_a_protocol_version_error() {
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().watch_run_phase = Some(99);
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
    peer.abort();
}

#[tokio::test]
async fn an_unknown_state_event_run_phase_is_a_protocol_version_error() {
    let (_dir, core, _access, listener) = setup(true).await;
    let key = core.session_key("session-1").await.unwrap();
    let peer_core = core.clone();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        publish_control(
            &mut stream,
            seal(
                &peer_core,
                SessionUpdate {
                    watch_id: "watch-1".into(),
                    session: Some(WireSessionKey {
                        host_id: "host-1".into(),
                        session_id: "session-1".into(),
                    }),
                    payload: Some(session_update::Payload::State(
                        whalerein_proto::SessionState {
                            session: Some(WireSessionKey {
                                host_id: "host-1".into(),
                                session_id: "session-1".into(),
                            }),
                            live_epoch: "epoch".into(),
                            revision: 2,
                            history_head: "bookmark:committed".into(),
                            run_phase: 99,
                            questions: None,
                            projection_id: "projection-1".into(),
                        },
                    )),
                },
            ),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(3)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    peer.abort();
}

#[tokio::test]
async fn an_unknown_version_check_run_phase_is_a_protocol_version_error() {
    let (_dir, core, access) = paired_access_only().await;
    access.host.lock().unwrap().version_checks = Some(vec![whalerein_proto::VersionCheck {
        watch_id: "watch-1".into(),
        revision: 1,
        run_phase: 99,
        live_epoch: "epoch".into(),
        history_head: "bookmark:committed".into(),
        projection_id: "projection-1".into(),
        questions: None,
    }]);
    let key = core.session_key("session-1").await.unwrap();
    match check_versions(&core, &key, "watch-1").await {
        LeaseRenewal::Terminal(error) => {
            assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
            assert_eq!(error.exit_code(), 9);
            assert_eq!(error.action(), "upgrade");
        }
        LeaseRenewal::Extended(_) => {
            panic!("an unknown run phase must not extend the observation lease")
        }
        _ => panic!("an unknown run phase must end the lease with an upgrade error"),
    }
}

#[tokio::test]
async fn an_unknown_approval_state_is_a_protocol_version_error() {
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().approvals = vec![raw_approval("approval-1", "session-1", 99)];
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
    peer.abort();
}

#[tokio::test]
async fn an_unexpected_watch_payload_is_a_protocol_version_error() {
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().wrong_payload = true;
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
    peer.abort();
}

#[tokio::test]
async fn an_unexpected_version_check_payload_is_a_protocol_version_error() {
    let (_dir, core, access) = paired_access_only().await;
    access.host.lock().unwrap().wrong_version_check_payload = true;
    let key = core.session_key("session-1").await.unwrap();
    match check_versions(&core, &key, "watch-1").await {
        LeaseRenewal::Terminal(error) => {
            assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
            assert_eq!(error.exit_code(), 9);
            assert_eq!(error.action(), "upgrade");
        }
        _ => panic!("an unrelated version-check payload must end the lease with an upgrade error"),
    }
}

#[tokio::test]
async fn an_unexpected_approvals_payload_is_a_protocol_version_error() {
    let (_dir, core, access, listener) = setup(false).await;
    access.host.lock().unwrap().wrong_approvals_payload = true;
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    peer.abort();
}

#[tokio::test]
async fn a_cross_session_approval_in_the_observation_is_a_security_error() {
    let (_dir, core, access, listener) = setup(false).await;
    {
        let mut host = access.host.lock().unwrap();
        host.approvals = vec![raw_approval(
            "approval-foreign",
            "session-2",
            whalerein_proto::ApprovalState::Pending as i32,
        )];
        // A buggy or mixed-version Host ignores the requested session filter.
        host.approval_filter_ignored = true;
    }
    let key = core.session_key("session-1").await.unwrap();
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    let error = drain_terminal_error_within(&mut observation, 3).await;
    assert_eq!(error.code(), "security_error", "{error}");
    peer.abort();
}

#[tokio::test]
async fn host_offline_during_observation_keeps_runtime_offline_until_presence_recovers() {
    let (_dir, core, _access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    let (offline_tx, offline_rx) = tokio::sync::oneshot::channel::<()>();
    let (online_tx, online_rx) = tokio::sync::oneshot::channel::<()>();
    let peer = tokio::spawn(async move {
        let mut stream = subscribe(&listener).await;
        let _ = offline_rx.await;
        crate::api::test_support::deliver(
            &mut stream,
            "presence/host-1",
            Vec::new(),
            vec![0],
            false,
            0,
        )
        .await;
        let _ = online_rx.await;
        crate::api::test_support::deliver(
            &mut stream,
            "presence/host-1",
            Vec::new(),
            vec![1],
            false,
            0,
        )
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let packet_bytes = whalerein_proto::default_transport_profile_values().packet_bytes;
    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::paged_conversation(30, packet_bytes),
            Cancellation::new(),
        )
        .await
        .unwrap();

    // Wait until the observation is live on the relay connection.
    tokio::time::timeout(Duration::from_secs(3), async {
        while core.runtime.state("host-1") != ConnectionState::Connected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("observation should reach Connected");

    // Hub goes offline while the conversation is open.
    let _ = offline_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                *observation.shared.last.lock().unwrap(),
                Some(CoreError::HostOffline)
            ) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("observation must immediately catch CoreError::HostOffline");

    // Give the observation retry loop a moment to enter backoff; runtime state
    // must stay `Offline` (never clobbered back to `Reconnecting`).
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        core.runtime.state("host-1"),
        ConnectionState::Offline,
        "observation retry loop must not overwrite Offline with Reconnecting"
    );

    // Hub returns online; presence transitions runtime back to Connected.
    let _ = online_tx.send(());
    tokio::time::timeout(Duration::from_secs(3), async {
        while core.runtime.state("host-1") != ConnectionState::Connected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("presence recovery must restore Connected");

    observation.close().await;
    peer.abort();
}

#[tokio::test]
async fn host_offline_without_a_presence_feed_marks_runtime_reconnecting() {
    let (_dir, core, access, listener) = setup(false).await;
    let key = core.session_key("session-1").await.unwrap();
    // Older Access nodes have no presence feed: the relay subscription stays
    // Connected while the Host endpoint answers HostOffline.
    access.host.lock().unwrap().host_online = false;
    let peer = tokio::spawn(async move {
        let _stream = subscribe(&listener).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let mut observation = core
        .observe_session(
            &key,
            ObservationInterests::conversation(),
            Cancellation::new(),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if matches!(
                *observation.shared.last.lock().unwrap(),
                Some(CoreError::HostOffline)
            ) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("observation must observe HostOffline from the handshake");

    tokio::time::timeout(Duration::from_secs(3), async {
        while core.runtime.state("host-1") != ConnectionState::Reconnecting {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("HostOffline without a presence projection must mark the runtime Reconnecting");

    observation.close().await;
    peer.abort();
}
