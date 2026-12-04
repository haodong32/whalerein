use super::coverage_tests::Fixture;
use super::*;
use whalerein_core::conversation::{
    content_block::{self, TextContent},
    AttemptOutcome, AttemptRef, ContentBlock, ConversationMessage, MessageRole,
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
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn cli_session_watch_timeout_without_once_is_a_clean_stop() {
    let fixture = Fixture::paired().await;
    let started = std::time::Instant::now();
    let outcome = fixture
        .run(&["session", "watch", "session-1", "--timeout", "0.2"])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    let value = outcome.to_json();
    assert_eq!(value["command"], "session.watch");
    assert_eq!(value["data"]["events"], 0);
    assert!(value["error"].is_null(), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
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
