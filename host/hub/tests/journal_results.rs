//! Journal result durability: control receipts survive recovery, while
//! content-bearing query/read results are never written to the database.

mod common;

use whalerein_hub::{
    HistoryMessage, OperationKind, OperationPayload, OperationTarget, QueueEntry, QueuePlacement,
    ReceiptState, SyntheticInstanceSpec,
};

use common::*;

const HISTORY_TOKEN: &str = "history-secret-7f3a";
const QUEUE_TOKEN: &str = "queue-secret-6c2b";
const SEND_TOKEN: &str = "send-secret-4a0c";
const ATTACHMENT_TOKEN: &str = "attachment-secret-9b2e";
const ATTACHMENT_TOKEN_B64: &str = "YXR0YWNobWVudC1zZWNyZXQtOWIyZQ==";

fn content_spec() -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_create()
        .with_send()
        .with_models()
        .with_session(session("native-a", "A", true, true, None))
        .with_history(vec![HistoryMessage {
            origin_attempt: None,
            authored_at_unix_ms: 0,
            message_id: "message-1".into(),
            delivery_id: None,
            role: "assistant".into(),
            text: format!("history content {HISTORY_TOKEN}"),
            blocks: Vec::new(),
        }])
        .with_queue(vec![QueueEntry {
            native_id: "queued-1".into(),
            delivery_id: None,
            position: 0,
            text: format!("queued content {QUEUE_TOKEN}"),
            placement: QueuePlacement::Queued,
            actions: Vec::new(),
            blocks: Vec::new(),
        }])
        .with_attachment(
            "att-ref",
            "text/plain",
            "note.txt",
            ATTACHMENT_TOKEN.as_bytes().to_vec(),
        )
}

fn create_op(id: &str, target: OperationTarget) -> whalerein_hub::RoutedOperation {
    op(
        id,
        target,
        OperationKind::CreateSession,
        OperationPayload::Create {
            preferred_session: None,
            cwd: Some("/tmp".into()),
            workspace: None,
            preset: None,
        },
    )
}

/// Scan the actual SQLite file, not just the filtered recovery APIs, so a
/// regression that writes a query result cannot hide behind `durable_result_kind`.
fn assert_no_persisted_query_content(fixture: &Fixture, operation_ids: &[&str], needles: &[&str]) {
    let path = fixture.dir.path().join("hub-state.sqlite");
    let conn = rusqlite::Connection::open(&path).expect("open hub database");
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(tables.iter().any(|table| table == "journal"), "{tables:?}");
    for table in &tables {
        let select = format!("SELECT * FROM \"{table}\"");
        let mut statement = conn.prepare(&select).unwrap();
        let columns: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for (index, column) in columns.iter().enumerate() {
                let value: rusqlite::types::Value = row.get(index).unwrap();
                let text = match value {
                    rusqlite::types::Value::Text(text) => text,
                    rusqlite::types::Value::Blob(bytes) => {
                        String::from_utf8_lossy(&bytes).into_owned()
                    }
                    _ => continue,
                };
                for needle in needles {
                    assert!(
                        !text.contains(needle),
                        "query content {needle} persisted in {table}.{column}: {text}"
                    );
                }
            }
        }
    }
    for operation_id in operation_ids {
        let rows: i64 = conn
            .query_row(
                "SELECT count(*) FROM journal WHERE operation_id = ?1",
                [operation_id],
                |row| row.get(0),
            )
            .expect("count journal rows");
        assert_eq!(
            rows, 0,
            "query operation {operation_id} must not journal any row"
        );
    }
}

#[tokio::test]
async fn content_bearing_query_results_are_never_journaled() {
    let fixture = fixture(vec![content_spec()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    let history = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session, "op-read"))
        .await
        .expect("read history");
    assert_eq!(history.state, ReceiptState::Confirmed);
    assert!(
        history
            .result
            .as_ref()
            .is_some_and(|value| value.to_string().contains(HISTORY_TOKEN)),
        "the immediate history result must carry the page: {history:?}"
    );
    assert!(
        fixture
            .hub
            .recover(&device(PHONE), "op-read")
            .expect("recover")
            .is_none(),
        "a history page must not be durable command state"
    );
    assert!(
        fixture
            .hub
            .command_result(&device(PHONE), "op-read")
            .expect("command result")
            .is_none(),
        "a history query must not be returned as a durable command result"
    );

    let models = fixture
        .hub
        .dispatch(&device(PHONE), models_op(&session, "op-models"))
        .await
        .expect("list models");
    assert_eq!(models.state, ReceiptState::Confirmed);
    assert!(models.result.is_some(), "the immediate catalog is returned");
    assert!(fixture
        .hub
        .recover(&device(PHONE), "op-models")
        .expect("recover")
        .is_none());

    let queue = fixture
        .hub
        .dispatch(
            &device(PHONE),
            op(
                "op-queue",
                OperationTarget::Session(session.clone()),
                OperationKind::QueueList,
                OperationPayload::QueueList,
            ),
        )
        .await
        .expect("queue list");
    assert_eq!(queue.state, ReceiptState::Confirmed);
    assert!(
        queue
            .result
            .as_ref()
            .is_some_and(|value| value.to_string().contains(QUEUE_TOKEN)),
        "the immediate queue result must carry the queued text: {queue:?}"
    );
    assert!(
        fixture
            .hub
            .recover(&device(PHONE), "op-queue")
            .expect("recover")
            .is_none(),
        "queued message text must not be durable command state"
    );

    let opened = fixture
        .hub
        .dispatch(
            &device(PHONE),
            attachment_open_op(&session, "att-ref", "op-open"),
        )
        .await
        .expect("open attachment");
    assert_eq!(opened.state, ReceiptState::Confirmed);
    let handle = opened
        .result
        .as_ref()
        .and_then(|value| value.get("handle"))
        .and_then(|value| value.as_str())
        .expect("public handle")
        .to_string();
    let pulled = fixture
        .hub
        .dispatch(
            &device(PHONE),
            attachment_pull_op(&session, &handle, 0, 8, "op-pull"),
        )
        .await
        .expect("pull attachment");
    assert_eq!(pulled.state, ReceiptState::Confirmed);
    assert!(
        fixture
            .hub
            .recover(&device(PHONE), "op-pull")
            .expect("recover")
            .is_none(),
        "attachment pull bytes must not be durable command state"
    );
    assert!(fixture
        .hub
        .command_result(&device(PHONE), "op-pull")
        .expect("command result")
        .is_none());

    assert_no_persisted_query_content(
        &fixture,
        &["op-read", "op-models", "op-queue", "op-pull"],
        &[
            HISTORY_TOKEN,
            QUEUE_TOKEN,
            ATTACHMENT_TOKEN,
            ATTACHMENT_TOKEN_B64,
        ],
    );
}

// A query that is rejected before dispatch (for example a source without the
// advertised capability) must still write no journal row. Otherwise a filter
// that only guards confirmed results would leak rejected query metadata or
// leave a row that a later safe retry has to explain.
#[tokio::test]
async fn a_rejected_query_operation_writes_no_journal_row() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_session(session("native-a", "A", true, true, None))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    let denied = fixture
        .hub
        .dispatch(&device(PHONE), models_op(&session, "op-models-denied"))
        .await
        .expect("a rejected query still returns its receipt");
    assert_eq!(denied.state, ReceiptState::Rejected, "{denied:?}");
    assert!(denied.result.is_none(), "{denied:?}");
    assert!(
        fixture
            .hub
            .recover(&device(PHONE), "op-models-denied")
            .expect("recover")
            .is_none(),
        "a rejected query must not be durable command state"
    );
    assert_no_persisted_query_content(&fixture, &["op-models-denied"], &[]);
}

#[tokio::test]
async fn a_retried_read_re_queries_instead_of_returning_a_missing_stored_result() {
    let fixture = fixture(vec![content_spec()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    let first = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session, "op-read-retry"))
        .await
        .expect("first read");
    assert_eq!(
        first
            .result
            .as_ref()
            .and_then(|value| value.get("messages"))
            .and_then(|value| value.as_array())
            .map(Vec::len),
        Some(1)
    );

    fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, SEND_TOKEN, "op-send-new"))
        .await
        .expect("send");

    let retried = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session, "op-read-retry"))
        .await
        .expect("retried read");
    assert_eq!(retried.state, ReceiptState::Confirmed);
    assert_eq!(
        retried
            .result
            .as_ref()
            .and_then(|value| value.get("messages"))
            .and_then(|value| value.as_array())
            .map(Vec::len),
        Some(2),
        "a retried safe read must return fresh content, not a result-less stored receipt"
    );
    assert!(
        retried
            .result
            .as_ref()
            .is_some_and(|value| value.to_string().contains(SEND_TOKEN)),
        "the retried page must include the newly committed message: {retried:?}"
    );
}

#[tokio::test]
async fn control_results_remain_recoverable_and_do_not_store_message_text() {
    let fixture = fixture(vec![content_spec()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, SEND_TOKEN, "op-send"))
        .await
        .expect("send");
    let send = fixture
        .hub
        .recover(&device(PHONE), "op-send")
        .expect("recover send")
        .expect("send result is durable");
    assert_eq!(send.state, ReceiptState::Confirmed);
    let send_result = send.result.expect("send result");
    assert_eq!(
        send_result
            .get("message_id")
            .and_then(|value| value.as_str()),
        Some("op-send")
    );
    assert!(send_result
        .get("source_locator")
        .and_then(|value| value.as_str())
        .is_some());
    assert!(send_result
        .get("projection_id")
        .and_then(|value| value.as_str())
        .is_some());
    assert!(
        !send_result.to_string().contains(SEND_TOKEN),
        "the send receipt must not persist the message text: {send_result}"
    );

    let reply = fixture
        .hub
        .dispatch(
            &device(PHONE),
            op(
                "op-reply",
                OperationTarget::Session(session.clone()),
                OperationKind::ReadMessageReply,
                OperationPayload::MessageReply {
                    submitted: "op-send".into(),
                },
            ),
        )
        .await
        .expect("reply evidence");
    assert_eq!(reply.state, ReceiptState::Confirmed);
    assert!(
        reply
            .result
            .as_ref()
            .is_some_and(|value| value.get("message_id") == Some(&serde_json::json!("op-send"))),
        "ReadMessageReply must still resolve the durable send identity: {reply:?}"
    );
    assert!(
        fixture
            .hub
            .recover(&device(PHONE), "op-reply")
            .expect("recover reply")
            .is_none(),
        "reply evidence is a query result, not durable command state"
    );

    let created = fixture
        .hub
        .dispatch(
            &device(PHONE),
            create_op(
                "op-create",
                OperationTarget::Instance(instance.public_id.clone()),
            ),
        )
        .await
        .expect("create");
    assert_eq!(created.state, ReceiptState::Confirmed);
    let created_recovered = fixture
        .hub
        .recover(&device(PHONE), "op-create")
        .expect("recover create")
        .expect("created session result is durable");
    assert!(
        created_recovered
            .result
            .as_ref()
            .and_then(|value| value.get("session_id"))
            .and_then(|value| value.as_str())
            .is_some(),
        "CreateSession recovery must retain the created session id"
    );

    let forked = fixture
        .hub
        .dispatch(&device(PHONE), fork_op(&session, "op-fork"))
        .await
        .expect("fork");
    assert_eq!(forked.state, ReceiptState::Confirmed);
    assert!(
        fixture
            .hub
            .recover(&device(PHONE), "op-fork")
            .expect("recover fork")
            .and_then(|receipt| receipt.result)
            .and_then(|value| value.get("session_id").cloned())
            .is_some(),
        "Fork recovery must retain the forked session id"
    );

    assert_no_persisted_query_content(&fixture, &["op-reply"], &[SEND_TOKEN]);
}
