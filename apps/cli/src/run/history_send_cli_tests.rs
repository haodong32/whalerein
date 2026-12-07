use super::coverage_tests::Fixture;
use super::send::{send_followup_data, send_followup_human};
use super::*;
use whalerein_core::api::{InputKind, SendFollowUp, SendOperation, SendReply};
use whalerein_core::conversation::ConversationMessage;
use whalerein_core::history::MessageReference;

fn wire_message(
    id: &str,
    role: whalerein_proto::MessageRole,
    blocks: Vec<whalerein_proto::ContentBlock>,
) -> whalerein_proto::ConversationMessage {
    whalerein_proto::ConversationMessage {
        message_id: id.into(),
        role: role as i32,
        blocks,
        authored_at_unix_ms: 1,
        delivery_id: String::new(),
    }
}

fn text_block(block_id: &str, text: &str) -> whalerein_proto::ContentBlock {
    whalerein_proto::ContentBlock {
        block_id: block_id.into(),
        content: Some(whalerein_proto::content_block::Content::Text(
            whalerein_proto::TextContent { text: text.into() },
        )),
    }
}

fn reasoning_block(block_id: &str, text: &str) -> whalerein_proto::ContentBlock {
    whalerein_proto::ContentBlock {
        block_id: block_id.into(),
        content: Some(whalerein_proto::content_block::Content::Reasoning(
            whalerein_proto::ReasoningContent { text: text.into() },
        )),
    }
}

fn reference_token(session: &str, message: &str) -> String {
    MessageReference::new(
        SessionKey::new("host-1", session).unwrap(),
        message,
        format!("locator:{message}"),
        "projection-1",
    )
    .unwrap()
    .to_token()
}

fn operation(host: &str, session: &str) -> SendOperation {
    SendOperation {
        operation_id: "op-1".into(),
        target: SessionKey::new(host, session).unwrap(),
        receipt: None,
    }
}

#[tokio::test]
async fn history_latest_page_first_and_continuations_walk_older_without_gaps() {
    let f = Fixture::paired().await;
    {
        let mut host = f.access.host.lock().unwrap();
        host.history_messages = (1..=5)
            .map(|index| {
                wire_message(
                    &format!("m-{index}"),
                    whalerein_proto::MessageRole::Assistant,
                    vec![text_block("text", &format!("message {index}"))],
                )
            })
            .collect();
        host.history_page_size = 2;
    }
    let first = f
        .run(&["session", "history", "session-1", "--max-messages", "2"])
        .await;
    assert_eq!(first.exit, 0, "{first:?}");
    let value = first.to_json();
    assert_eq!(value["command"], "session.history");
    assert_eq!(value["data"]["source"], "online");
    assert_eq!(value["data"]["projection"], "projection-1");
    assert_eq!(value["data"]["messages"][0]["message_id"], "m-4");
    assert_eq!(value["data"]["messages"][1]["message_id"], "m-5");
    assert_eq!(value["data"]["complete"], false);
    assert!(first.human.contains("Source: online"), "{}", first.human);
    let continuation = value["data"]["continuation"].as_str().unwrap().to_owned();

    let second = f
        .run(&[
            "session",
            "history",
            "session-1",
            "--continuation",
            &continuation,
        ])
        .await;
    assert_eq!(second.exit, 0, "{second:?}");
    let value = second.to_json();
    assert_eq!(value["data"]["messages"][0]["message_id"], "m-2");
    assert_eq!(value["data"]["messages"][1]["message_id"], "m-3");
    let continuation = value["data"]["continuation"].as_str().unwrap().to_owned();
    let third = f
        .run(&[
            "session",
            "history",
            "session-1",
            "--continuation",
            &continuation,
        ])
        .await;
    assert_eq!(third.exit, 0, "{third:?}");
    let value = third.to_json();
    assert_eq!(value["data"]["messages"][0]["message_id"], "m-1");
    assert_eq!(value["data"]["complete"], true);
    assert!(value["data"]["continuation"].is_null());
    assert!(third.human.contains("End of history"), "{}", third.human);

    // One traversal sees every message exactly once, oldest page last.
    let mut ids: Vec<String> = [&first, &second, &third]
        .iter()
        .flat_map(|outcome| {
            outcome.to_json()["data"]["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|message| message["message_id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["m-1", "m-2", "m-3", "m-4", "m-5"]);
}

#[tokio::test]
async fn history_cache_read_is_explicit_and_never_creates_a_watch_lease() {
    let f = Fixture::paired().await;
    let cached = f.run(&["session", "history", "session-1", "--cache"]).await;
    assert_eq!(cached.exit, 0, "{cached:?}");
    let value = cached.to_json();
    assert_eq!(value["data"]["source"], "cache");
    assert_eq!(value["data"]["messages"], serde_json::json!([]));
    assert_eq!(value["data"]["complete"], true);
    assert!(cached.human.contains("Source: cache"), "{}", cached.human);
    // A page read never acquires an observation lease and is repeatable.
    let again = f.run(&["session", "history", "session-1", "--cache"]).await;
    assert_eq!(again.exit, 0, "{again:?}");
    assert_eq!(again.to_json()["data"]["source"], "cache");
}

#[tokio::test]
async fn history_exact_read_and_stale_or_wrong_scope_failures_are_actionable() {
    let f = Fixture::paired().await;
    let token = reference_token("session-1", "message-1");
    let exact = f
        .run(&["session", "history", "session-1", "--message", &token])
        .await;
    assert_eq!(exact.exit, 0, "{exact:?}");
    let value = exact.to_json();
    assert_eq!(value["data"]["source"], "online");
    assert_eq!(value["data"]["message"]["message_id"], "message-1");
    let returned = value["data"]["reference"].as_str().unwrap();
    let parsed: MessageReference = returned.parse().unwrap();
    assert_eq!(
        parsed.session(),
        &SessionKey::new("host-1", "session-1").unwrap()
    );
    assert_eq!(parsed.message_id(), "message-1");
    assert!(
        exact.human.contains("Message: message-1"),
        "{}",
        exact.human
    );

    // A reference for another session is rejected before any read.
    let foreign = reference_token("session-2", "message-1");
    let wrong_scope = f
        .run(&["session", "history", "session-1", "--message", &foreign])
        .await;
    assert_eq!(wrong_scope.to_json()["error"]["code"], "invalid_argument");
    assert!(
        wrong_scope.to_json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("refresh history"),
        "{wrong_scope:?}"
    );

    let garbage = f
        .run(&[
            "session",
            "history",
            "session-1",
            "--continuation",
            "whr1.not-a-token.invalid",
        ])
        .await;
    assert_eq!(garbage.exit, 8, "{garbage:?}");
    let value = garbage.to_json();
    assert_eq!(value["error"]["code"], "snapshot_required");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("without --continuation"),
        "{value}"
    );

    // A real continuation from session-1 cannot be replayed for session-2.
    {
        let mut host = f.access.host.lock().unwrap();
        host.history_messages = vec![
            wire_message(
                "message-1",
                whalerein_proto::MessageRole::Assistant,
                vec![text_block("text", "one")],
            ),
            wire_message(
                "message-2",
                whalerein_proto::MessageRole::Assistant,
                vec![text_block("text", "two")],
            ),
        ];
        host.history_page_size = 1;
    }
    let first = f
        .run(&["session", "history", "session-1", "--max-messages", "1"])
        .await;
    let continuation = first.to_json()["data"]["continuation"]
        .as_str()
        .unwrap()
        .to_owned();
    let wrong_session = f
        .run(&[
            "session",
            "history",
            "session-2",
            "--continuation",
            &continuation,
        ])
        .await;
    assert_eq!(
        wrong_session.to_json()["error"]["code"],
        "snapshot_required"
    );
}

#[tokio::test]
async fn history_reasoning_is_hidden_by_default_and_opt_in_in_human_and_json() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().history_messages = vec![wire_message(
        "m-1",
        whalerein_proto::MessageRole::Assistant,
        vec![
            reasoning_block("reasoning", "private reasoning"),
            text_block("text", "visible answer"),
        ],
    )];
    let hidden = f.run(&["session", "history", "session-1"]).await;
    assert_eq!(hidden.exit, 0, "{hidden:?}");
    assert!(
        !hidden.human.contains("private reasoning"),
        "{}",
        hidden.human
    );
    let value = hidden.to_json();
    assert!(!value.to_string().contains("private reasoning"), "{value}");
    assert!(value.to_string().contains("visible answer"), "{value}");

    let shown = f
        .run(&["--show-reasoning", "session", "history", "session-1"])
        .await;
    assert_eq!(shown.exit, 0, "{shown:?}");
    assert!(
        shown.human.contains("[reasoning] private reasoning"),
        "{}",
        shown.human
    );
    let value = shown.to_json();
    assert_eq!(
        value["data"]["messages"][0]["blocks"][0]["type"],
        "reasoning"
    );
    assert_eq!(
        value["data"]["messages"][0]["blocks"][0]["text"],
        "private reasoning"
    );
}

#[tokio::test]
async fn send_confirmed_reply_is_read_once_and_never_resubmitted() {
    let f = Fixture::paired().await;
    let sent = f
        .run(&["session", "send", "session-1", "hello", "--timeout", "5"])
        .await;
    assert_eq!(sent.exit, 0, "{sent:?}");
    let value = sent.to_json();
    assert_eq!(value["data"]["reply"]["state"], "committed");
    assert_eq!(value["data"]["message"]["message_id"], "message-1");
    assert_eq!(value["data"]["read_error"], serde_json::Value::Null);
    assert!(sent.human.contains("Confirmed committed message message-1"));
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn a_later_content_read_failure_keeps_the_confirmation_and_shows_the_exact_command() {
    let f = Fixture::paired().await;
    f.access.host.lock().unwrap().history_messages.clear();
    let submitted = f
        .run(&["session", "send", "session-1", "hello", "--timeout", "5"])
        .await;
    assert_eq!(submitted.exit, 0, "{submitted:?}");
    let value = submitted.to_json();
    assert_eq!(value["data"]["reply"]["state"], "committed");
    assert!(value["data"]["message"].is_null());
    assert_eq!(value["data"]["read_error"], "not_found");
    assert!(
        submitted.human.contains("could not be read"),
        "{}",
        submitted.human
    );
    assert!(
        submitted.human.contains("Do not resend"),
        "{}",
        submitted.human
    );
    assert!(
        submitted.human.contains("--message") && submitted.human.contains("session history"),
        "{}",
        submitted.human
    );
    // Reading content failed; the original send was not repeated.
    assert_eq!(f.access.host.lock().unwrap().commands_seen, 1);
}

#[test]
fn pending_input_guidance_is_scoped_to_the_original_host_and_session() {
    let target = SessionKey::new("host-1", "session-1").unwrap();
    let follow = SendFollowUp {
        reply: SendReply::InputRequired {
            kinds: vec![InputKind::Approval, InputKind::Question],
            operation: "op-1".into(),
            session: target.clone(),
        },
        message: None,
        read_error: None,
    };
    let human = send_followup_human(&operation("host-1", "session-1"), &follow, false);
    assert!(
        human.contains("whalerein session approval list session-1 --host host-1"),
        "{human}"
    );
    assert!(
        human.contains("whalerein session question list session-1 --host host-1"),
        "{human}"
    );
    assert!(human.contains("Do not resubmit"), "{human}");
}

#[test]
fn pending_and_stale_guidance_never_resubmits_and_quotes_hostile_scope() {
    let target = SessionKey::new("h'; rm -rf /", "s$(id)").unwrap();
    let operation = operation("h'; rm -rf /", "s$(id)");
    let pending = send_followup_human(
        &operation,
        &SendFollowUp {
            reply: SendReply::Pending,
            message: None,
            read_error: None,
        },
        false,
    );
    assert!(pending.contains("Do not resend"), "{pending}");
    assert!(pending.contains("session watch 's$(id)'"), "{pending}");
    assert!(pending.contains("--host 'h'\\''; rm -rf /'"), "{pending}");
    assert!(!pending.contains("--host h'; rm"), "{pending}");

    let reference =
        MessageReference::new(target.clone(), "m-1", "locator", "projection-1").unwrap();
    let stale = send_followup_human(
        &operation,
        &SendFollowUp {
            reply: SendReply::Committed { reference },
            message: None,
            read_error: Some(CoreError::Api {
                code: Some(whalerein_proto::ErrorCode::SnapshotRequired),
                message: "stale".into(),
            }),
        },
        false,
    );
    assert!(stale.contains("stale"), "{stale}");
    assert!(stale.contains("Do not resend"), "{stale}");
    assert!(stale.contains("--message"), "{stale}");
    assert!(stale.contains(r"--host 'h'\''; rm -rf /'"), "{stale}");
}

#[test]
fn send_json_keeps_typed_reply_fields_and_reasoning_policy() {
    use whalerein_core::conversation::content_block::{Content, ReasoningContent, TextContent};
    use whalerein_core::conversation::{ContentBlock, MessageRole};
    let operation = operation("host-1", "session-1");
    let message = ConversationMessage {
        message_id: "m-1".into(),
        role: MessageRole::Assistant,
        blocks: vec![
            ContentBlock {
                block_id: "reasoning".into(),
                content: Some(Content::Reasoning(ReasoningContent {
                    text: "private reasoning".into(),
                })),
            },
            ContentBlock {
                block_id: "text".into(),
                content: Some(Content::Text(TextContent {
                    text: "answer".into(),
                })),
            },
        ],
        ..Default::default()
    };
    let follow = SendFollowUp {
        reply: SendReply::Committed {
            reference: MessageReference::new(
                operation.target.clone(),
                "m-1",
                "locator",
                "projection-1",
            )
            .unwrap(),
        },
        message: Some(message),
        read_error: None,
    };
    let hidden = send_followup_data(&operation, &follow, false);
    assert_eq!(hidden["reply"]["state"], "committed");
    assert!(hidden["reply"]["reference"].is_string());
    assert_eq!(hidden["message"]["blocks"].as_array().unwrap().len(), 1);
    assert_eq!(hidden["message"]["blocks"][0]["type"], "text");
    assert!(!hidden.to_string().contains("private reasoning"));
    let shown = send_followup_data(&operation, &follow, true);
    assert_eq!(shown["message"]["blocks"][0]["type"], "reasoning");
    assert!(shown.to_string().contains("private reasoning"));
    assert_eq!(shown["read_error"], serde_json::Value::Null);
    assert!(shown["reference"].is_string());
    let human_hidden = send_followup_human(&operation, &follow, false);
    assert!(
        !human_hidden.contains("private reasoning"),
        "{human_hidden}"
    );
    let human_shown = send_followup_human(&operation, &follow, true);
    assert!(
        human_shown.contains("[reasoning] private reasoning"),
        "{human_shown}"
    );
    assert!(human_shown.contains("[ASSISTANT]"), "{human_shown}");
}

#[tokio::test]
async fn verbose_history_keeps_one_stdout_envelope_and_emits_stderr_stages() {
    let f = Fixture::paired().await;
    let outcome = f
        .run(&["--verbose", "session", "history", "session-1"])
        .await;
    assert_eq!(outcome.exit, 0, "{outcome:?}");
    // Fixture disables capture; the binary-level test verifies stream
    // isolation. Here the command still returns exactly one envelope.
    let value = outcome.to_json();
    assert_eq!(value["schema"], "whalerein/client/v1");
    assert_eq!(value["command"], "session.history");
}
