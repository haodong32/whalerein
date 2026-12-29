use super::coverage_tests::{approval as seeded_approval, Fixture};
use super::*;
use whalerein_core::api::test_support::wire as whalerein_proto;
use whalerein_core::api::{QuestionBatchInfo, QuestionStamp, QuestionView};
use whalerein_core::conversation::{
    content_block::{self, TextContent},
    Approval, ApprovalState, AttemptOutcome, AttemptRef, ContentBlock, ConversationMessage,
    MessageRole, RunPhase, SessionState,
};

fn session_key() -> SessionKey {
    SessionKey::new("host-1", "session-1").unwrap()
}

fn attempt() -> AttemptRef {
    AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "attempt-1".into(),
    }
}

fn text_message(text: &str) -> ViewUpdate {
    ViewUpdate::Message {
        message: ConversationMessage {
            message_id: "message-1".into(),
            role: MessageRole::Assistant,
            blocks: vec![ContentBlock {
                block_id: "text".into(),
                content: Some(content_block::Content::Text(TextContent {
                    text: text.into(),
                })),
            }],
            authored_at_unix_ms: 1,
            delivery_id: None,
        },
        origin: Some(attempt()),
        preview_prefix: None,
    }
}

// AC-13 tail-human/JSON: both renderers consume the same Core-owned typed
// event, and JSON keeps its documented envelope without wire/native DTOs.
#[test]
fn cli_session_observation_ac_13_tail_human_and_json_shape_is_unchanged() {
    let key = session_key();
    let update = text_message("hello");
    let human = render_tail_event(false, &mut TailRenderer::default(), &key, &update, false);
    assert_eq!(human, "[committed: ASSISTANT] hello\n");
    let line = render_tail_event(true, &mut TailRenderer::default(), &key, &update, false);
    assert!(line.ends_with('\n'), "{line:?}");
    let value: serde_json::Value = serde_json::from_str(line.trim_end()).unwrap();
    assert_eq!(value["schema"], "whalerein/client/v1");
    assert_eq!(value["command"], "session.watch");
    assert_eq!(value["data"]["event"]["type"], "message");
    assert_eq!(value["data"]["event"]["session"]["host_id"], "host-1");
    assert_eq!(value["data"]["event"]["session"]["session_id"], "session-1");
    assert_eq!(value["data"]["event"]["blocks"][0]["type"], "text");
    assert_eq!(value["data"]["event"]["blocks"][0]["text"], "hello");
    assert!(value["data"]["event"].get("payload").is_none());
    assert!(value["data"]["event"].get("data_json").is_none());
}

// AC-13 tail-completion: `--once` completes only on visible output, not on
// state/reset metadata or a committed attempt marker.
#[test]
fn cli_session_observation_ac_13_tail_completion_tracks_visible_output() {
    let key = session_key();
    let mut renderer = TailRenderer::default();
    let state = ViewUpdate::State(Default::default());
    assert!(!render_tail_event(false, &mut renderer, &key, &state, false).is_empty());
    assert!(!is_tail_output(&state, false));
    assert!(!is_tail_output(&ViewUpdate::Reset, false));
    assert!(!is_tail_output(
        &ViewUpdate::Preview {
            attempt: attempt(),
            block_id: "text".into(),
            kind: whalerein_core::conversation::BlockKind::Text,
            text: String::new(),
            replace: false,
            incomplete: false,
        },
        false
    ));
    assert!(is_tail_output(&text_message("done"), false));
    assert!(is_tail_output(
        &ViewUpdate::Preview {
            attempt: attempt(),
            block_id: "text".into(),
            kind: whalerein_core::conversation::BlockKind::Text,
            text: "live".into(),
            replace: false,
            incomplete: false,
        },
        false
    ));
    assert!(is_tail_output(
        &ViewUpdate::AttemptEnded {
            attempt: attempt(),
            outcome: AttemptOutcome::Abandoned,
        },
        false
    ));
    assert!(!is_tail_output(
        &ViewUpdate::AttemptEnded {
            attempt: attempt(),
            outcome: AttemptOutcome::Committed,
        },
        false
    ));
}

#[tokio::test]
async fn cli_watch_requests_bounded_history_at_the_watch_cut() {
    use whalerein_core::api::test_support::HistoryReadGate;

    let fixture = Fixture::paired().await;
    let (entered, bounded_read) = tokio::sync::oneshot::channel();
    let (release, wait_for_release) = tokio::sync::oneshot::channel();
    fixture.access.host.lock().unwrap().history_reverse_gate = Some(HistoryReadGate {
        entered,
        release: wait_for_release,
    });
    let args = ["session", "watch", "session-1", "--timeout", "3"];
    let outcome = async {
        tokio::time::timeout(Duration::from_secs(2), bounded_read)
            .await
            .expect("watch should request a bounded history page")
            .unwrap();
        release.send(()).unwrap();
    };
    let (watched, ()) = tokio::join!(fixture.run(&args), outcome);
    assert_eq!(watched.exit, 0, "{watched:?}");
    assert_eq!(watched.to_json()["data"]["events"], 0);
}

// AC-13 tail-once: an observation with no visible output reaches the
// caller's deadline and reports the unchanged timeout envelope.
#[tokio::test]
async fn cli_session_observation_ac_13_watch_once_without_visible_output_times_out() {
    let fixture = Fixture::paired().await;
    let started = std::time::Instant::now();
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--once",
            "--timeout",
            "0.2",
        ])
        .await;
    assert_eq!(outcome.exit, 7, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["schema"], "whalerein/client/v1");
    assert_eq!(value["command"], "session.watch");
    assert_eq!(value["error"]["code"], "timeout");
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[tokio::test]
async fn cli_session_watch_timeout_without_once_is_a_clean_stop() {
    let fixture = Fixture::paired().await;
    let started = std::time::Instant::now();
    let outcome = fixture
        .run(&["session", "watch", "session-1", "--timeout", "1"])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["command"], "session.watch");
    assert_eq!(value["data"]["events"], 0);
    assert!(value["error"].is_null(), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[tokio::test]
async fn cli_session_observation_ac_13_question_list_is_one_shot_with_stamp() {
    let fixture = Fixture::paired().await;
    let before = fixture.access.host.lock().unwrap().question_reads;
    let outcome = fixture
        .run(&["session", "question", "list", "session-1"])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert!(outcome.human.contains("batch batch-1"));
    assert!(outcome.human.contains("Synthetic question"));
    let value = outcome.to_json();
    assert_eq!(
        value["data"]["stamp"]["observation_epoch"],
        "question-epoch-1"
    );
    assert_eq!(value["data"]["stamp"]["revision"], 1);
    assert_eq!(value["data"]["complete"], true);
    assert_eq!(value["data"]["next_cursor"], "");
    assert_eq!(value["data"]["batches"][0]["batch_id"], "batch-1");
    assert_eq!(
        fixture.access.host.lock().unwrap().question_reads,
        before + 1
    );
    assert!(value["data"].get("availability").is_none());
    assert!(value["data"].get("unavailable_code").is_none());
    assert!(value["data"].get("payload").is_none());
}

#[tokio::test]
async fn cli_session_observation_ac_21_answer_rejects_stale_batch_without_submission() {
    let fixture = Fixture::paired().await;
    let answers = fixture.directory.path().join("answers.json");
    std::fs::write(&answers, r#"{"answers":[{"id":"q","selected":["A"]}]}"#).unwrap();
    let before = fixture.access.host.lock().unwrap().commands_seen;
    let stale = fixture
        .run(&[
            "session",
            "question",
            "answer",
            "session-1",
            "batch-1",
            "--epoch",
            "epoch",
            "--version",
            "2",
            "--digest",
            &"07".repeat(32),
            "--phase",
            "QUESTION_CONTINUED",
            "--input",
            answers.to_str().unwrap(),
        ])
        .await;
    assert_eq!(stale.exit, 8, "{stale:?}");
    let value = stale.to_json();
    assert_eq!(value["error"]["code"], "conflict");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("question changed"));
    assert_eq!(fixture.access.host.lock().unwrap().commands_seen, before);
}

fn idle_state_payload(
    run_phase: RunPhase,
    approvals: Vec<Approval>,
    approvals_loaded: bool,
) -> SessionEventPayload {
    SessionEventPayload::Conversation(ViewUpdate::State(SessionState {
        run_phase,
        approvals,
        approvals_loaded,
        ..Default::default()
    }))
}

fn pending_approval() -> Approval {
    Approval {
        state: ApprovalState::Pending,
        ..Default::default()
    }
}

fn question_payload(answerable: bool) -> SessionEventPayload {
    SessionEventPayload::Questions(QuestionView::current(
        QuestionStamp {
            observation_epoch: "epoch".into(),
            revision: 1,
        },
        vec![QuestionBatchInfo {
            session_id: "session-1".into(),
            batch_id: "batch-1".into(),
            source_epoch: "epoch".into(),
            version: 1,
            digest: vec![7; 32],
            phase: "QUESTION_OPEN".into(),
            questions: Vec::new(),
            answerable,
            content_unavailable: false,
        }],
    ))
}

#[test]
fn until_idle_gate_reads_core_state_and_waits_for_initial_questions() {
    // An idle state arriving before the initial question facet settles must not
    // exit as `idle`; if an answerable question arrives next, it wins.
    let mut gate = UntilIdleGate::default();
    assert_eq!(
        gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), true)),
        None
    );
    assert_eq!(
        gate.observe(&SessionEventPayload::Questions(QuestionView::loading())),
        None
    );
    assert_eq!(
        gate.observe(&question_payload(true)),
        Some("awaiting_question")
    );

    // Once the question facet settles with no answerable batch (Current or
    // Unsupported), the pending idle state completes immediately.
    let mut settled_gate = UntilIdleGate::default();
    assert_eq!(
        settled_gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), true)),
        None
    );
    assert_eq!(settled_gate.observe(&question_payload(false)), Some("idle"));

    let mut unsupported_gate = UntilIdleGate::default();
    assert_eq!(
        unsupported_gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), true)),
        None
    );
    assert_eq!(
        unsupported_gate.observe(&SessionEventPayload::Questions(QuestionView {
            freshness: QuestionFreshness::Unsupported,
            stamp: None,
            batches: Vec::new(),
            error: None,
        })),
        Some("idle")
    );

    // With questions already settled, running / unloaded approvals / stopping /
    // reset keep watching, while pending approval wins over idle.
    let mut state_gate = UntilIdleGate::default();
    assert_eq!(state_gate.observe(&question_payload(false)), None);
    assert_eq!(
        state_gate.observe(&idle_state_payload(RunPhase::Running, Vec::new(), true)),
        None
    );
    assert_eq!(
        state_gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), false)),
        None
    );
    assert_eq!(
        state_gate.observe(&idle_state_payload(RunPhase::Stopping, Vec::new(), true)),
        None
    );
    assert_eq!(
        state_gate.observe(&SessionEventPayload::HistoryUnavailable { code: "x".into() }),
        None
    );
    assert_eq!(
        state_gate.observe(&SessionEventPayload::Conversation(ViewUpdate::Reset)),
        None
    );
    assert_eq!(
        state_gate.observe(&idle_state_payload(
            RunPhase::Idle,
            vec![pending_approval()],
            true
        )),
        Some("awaiting_approval")
    );
    let mut approved = pending_approval();
    approved.state = ApprovalState::Approved;
    assert_eq!(
        state_gate.observe(&idle_state_payload(RunPhase::Idle, vec![approved], true)),
        None,
        "Reset cleared question readiness; idle must wait for a fresh authoritative facet"
    );
    assert_eq!(state_gate.observe(&question_payload(false)), Some("idle"));
}

#[test]
fn until_idle_gate_does_not_settle_stale_or_unavailable_questions() {
    // A retained stale or failed question read cannot prove there is no
    // pending question; only Current (or the explicit no-capability
    // Unsupported facet) may settle it.
    for pending in [
        SessionEventPayload::Questions(QuestionView::stale(None, Vec::new(), "connection_lost")),
        SessionEventPayload::Questions(QuestionView::unavailable(None, Vec::new(), "unavailable")),
    ] {
        let mut gate = UntilIdleGate::default();
        assert_eq!(
            gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), true)),
            None
        );
        assert_eq!(gate.observe(&pending), None);
        assert_eq!(
            gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), true)),
            None
        );
        assert_eq!(gate.observe(&question_payload(false)), Some("idle"));
    }
}

#[test]
fn until_idle_gate_resets_question_settled_on_reset_and_stale() {
    let mut gate = UntilIdleGate::default();
    assert_eq!(gate.observe(&question_payload(false)), None);
    assert_eq!(
        gate.observe(&SessionEventPayload::Conversation(ViewUpdate::Reset)),
        None
    );
    assert_eq!(
        gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), true)),
        None
    );
    assert_eq!(gate.observe(&question_payload(false)), Some("idle"));

    let mut gate = UntilIdleGate::default();
    assert_eq!(gate.observe(&question_payload(false)), None);
    assert_eq!(
        gate.observe(&SessionEventPayload::Questions(QuestionView::stale(
            None,
            Vec::new(),
            "connection_lost",
        ))),
        None
    );
    assert_eq!(
        gate.observe(&idle_state_payload(RunPhase::Idle, Vec::new(), true)),
        None
    );
    assert_eq!(gate.observe(&question_payload(false)), Some("idle"));
}

fn version_check(
    revision: u64,
    run_phase: whalerein_proto::RunPhase,
) -> whalerein_proto::VersionCheck {
    whalerein_proto::VersionCheck {
        watch_id: "watch-1".into(),
        revision,
        run_phase: run_phase as i32,
        live_epoch: "epoch".into(),
        history_head: "bookmark:committed".into(),
        projection_id: "projection-1".into(),
        questions: Some(whalerein_proto::QuestionDescriptor {
            availability: whalerein_proto::QuestionAvailability::Available as i32,
            unavailable_code: String::new(),
            stamp: Some(whalerein_proto::QuestionStamp {
                observation_epoch: "question-epoch-1".into(),
                revision: 1,
            }),
        }),
    }
}

/// Keep the fixture's default question batch non-answerable.
///
/// The fake Host serves one question batch on every question read. Tests that
/// assert an idle or approval stop must not race an answerable question, which
/// is itself a valid `--until-idle` stop condition; the question case below
/// keeps the default answerable batch on purpose.
fn settle_fixture_questions(fixture: &Fixture) {
    fixture.access.host.lock().unwrap().question_phase =
        whalerein_proto::QuestionPhase::QuestionSettled;
}

#[tokio::test]
async fn cli_session_watch_until_idle_exits_immediately_when_already_idle() {
    let fixture = Fixture::paired().await;
    settle_fixture_questions(&fixture);
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "10",
        ])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["command"], "session.watch");
    assert_eq!(value["data"]["stop_reason"], "idle");
    assert!(value["error"].is_null(), "{outcome:?}");
}

#[tokio::test]
async fn cli_session_watch_until_idle_exits_on_a_pending_approval() {
    let fixture = Fixture::paired().await;
    settle_fixture_questions(&fixture);
    fixture.access.host.lock().unwrap().approvals = vec![seeded_approval(
        "pending-1",
        whalerein_proto::ApprovalState::Pending,
    )];
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "10",
        ])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert_eq!(
        outcome.to_json()["data"]["stop_reason"],
        "awaiting_approval",
        "{outcome:?}"
    );
}

#[tokio::test]
async fn cli_session_watch_until_idle_does_not_stop_on_unloaded_approvals() {
    let fixture = Fixture::paired().await;
    settle_fixture_questions(&fixture);
    // The first bounded approval read fails transiently, so the baseline state
    // carries `approvals_loaded == false` and must not look idle. The next lease
    // tick retries the read and only then reports idle.
    fixture.access.host.lock().unwrap().approval_list_error_once =
        Some(whalerein_proto::ErrorCode::Unavailable);
    let started = std::time::Instant::now();
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "20",
        ])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert_eq!(outcome.to_json()["data"]["stop_reason"], "idle");
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "an unloaded approvals baseline must not stop the watch: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn cli_session_watch_until_idle_exits_on_an_answerable_question_even_when_idle() {
    let fixture = Fixture::paired().await;
    // The fixture leaves the run phase idle and serves an answerable question
    // batch. The gate must wait for the initial question snapshot so the idle
    // state cannot win the race over `awaiting_question`.
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "15",
        ])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert_eq!(
        outcome.to_json()["data"]["stop_reason"],
        "awaiting_question",
        "{outcome:?}"
    );
}

#[tokio::test]
async fn cli_session_watch_until_idle_exits_on_an_answerable_question() {
    let fixture = Fixture::paired().await;
    {
        let mut host = fixture.access.host.lock().unwrap();
        // Keep the run phase running until a question arrives so the idle
        // baseline cannot win the race.
        host.watch_run_phase = Some(whalerein_proto::RunPhase::Running as i32);
        host.version_checks = Some(vec![version_check(1, whalerein_proto::RunPhase::Running)]);
    }
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "15",
        ])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert_eq!(
        outcome.to_json()["data"]["stop_reason"],
        "awaiting_question",
        "{outcome:?}"
    );
}

#[tokio::test]
async fn cli_session_watch_until_idle_waits_for_a_running_session_to_become_idle() {
    let fixture = Fixture::paired().await;
    settle_fixture_questions(&fixture);
    {
        let mut host = fixture.access.host.lock().unwrap();
        host.watch_run_phase = Some(whalerein_proto::RunPhase::Running as i32);
        // The first lease tick observes a newer revision that reports idle.
        host.version_checks = Some(vec![version_check(2, whalerein_proto::RunPhase::Idle)]);
    }
    let started = std::time::Instant::now();
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "20",
        ])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    assert_eq!(outcome.to_json()["data"]["stop_reason"], "idle");
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "the running baseline must not stop the watch: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn cli_session_watch_until_idle_reports_the_timeout_that_fires_first() {
    let fixture = Fixture::paired().await;
    settle_fixture_questions(&fixture);
    {
        let mut host = fixture.access.host.lock().unwrap();
        // A running session that never settles: the explicit deadline is the
        // only stop condition that can fire.
        host.watch_run_phase = Some(whalerein_proto::RunPhase::Running as i32);
        host.version_checks = Some(vec![version_check(1, whalerein_proto::RunPhase::Running)]);
    }
    let outcome = fixture
        .run(&[
            "session",
            "watch",
            "session-1",
            "--until-idle",
            "--timeout",
            "1",
        ])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["data"]["stop_reason"], "timeout", "{outcome:?}");
    assert!(value["error"].is_null(), "{outcome:?}");
}
