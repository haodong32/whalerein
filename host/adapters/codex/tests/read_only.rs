//! Read-only local Codex sources must project the same committed history as
//! managed read-write connections over the same store.

#![cfg(unix)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use support::*;
use whalerein_hub::types::{Interests, NativeSessionId, SourceEvent};
use whalerein_hub_codex::AgentAdapter;

/// The local profile resolves `CODEX_HOME`/`WHALEREIN_CODEX_SOCKET` from the
/// process environment; serialize the tests that mutate it.
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn local_read_only(
    store: &Arc<FakeStore>,
    server: &FakeServer,
    binary: &std::path::Path,
) -> Arc<dyn whalerein_hub_codex::AgentConnection> {
    // A local Codex source is discovered through the user's CODEX_HOME and
    // private app-server socket.
    std::env::set_var("CODEX_HOME", &store.home);
    std::env::set_var("WHALEREIN_CODEX_SOCKET", &server.socket);
    let local = external_adapter(store, &server.socket, binary).with_local_profile();
    let candidate = local
        .discover()
        .await
        .expect("local discovery")
        .into_iter()
        .find(|candidate| candidate.profile == "local")
        .expect("local Codex candidate");
    local
        .attach(&candidate)
        .await
        .expect("attach read-only local Codex")
        .connection
}

#[tokio::test]
async fn committed_history_excludes_in_progress_turns_for_read_write_and_read_only() {
    let _serial = ENV_LOCK.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    std::fs::create_dir_all(&store.home).unwrap();
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());

    let external = external_adapter(&store, &server.socket, &binary);
    let read_write = attach_connection(&external, &server.socket).await;
    let read_only = local_read_only(&store, &server, &binary).await;

    let thread = store.seed_thread("/tmp/project", "seed").await;
    let _active = server.terminal_turn(&thread, "active prompt").await;
    let id = NativeSessionId(thread.clone());
    let rw = read_write.read_history(&id, None, 50).await.unwrap();
    let ro = read_only.read_history(&id, None, 50).await.unwrap();

    let rw_ids: Vec<_> = rw
        .messages
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    let ro_ids: Vec<_> = ro
        .messages
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    assert!(
        rw.messages
            .iter()
            .all(|message| !message.text.contains("active prompt")),
        "read-write history advertised an in-progress turn: {:?}",
        rw.messages
            .iter()
            .map(|message| &message.text)
            .collect::<Vec<_>>()
    );
    assert!(
        ro.messages
            .iter()
            .all(|message| !message.text.contains("active prompt")),
        "read-only history advertised an in-progress turn: {:?}",
        ro.messages
            .iter()
            .map(|message| &message.text)
            .collect::<Vec<_>>()
    );
    assert_eq!(rw_ids, ro_ids);
    assert_eq!(rw.head_cursor, ro.head_cursor);
    assert!(rw.complete);
}

/// A thread created before its first user message has no rollout yet. The
/// read-write path projects that as an empty complete page and an empty watch
/// baseline; the read-only local observer must agree instead of failing with a
/// protocol error (or refusing to watch) for the same store.
#[tokio::test]
async fn read_only_history_and_watch_agree_for_an_empty_thread() {
    let _serial = ENV_LOCK.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    std::fs::create_dir_all(&store.home).unwrap();
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());

    let external = external_adapter(&store, &server.socket, &binary);
    let read_write = attach_connection(&external, &server.socket).await;
    let read_only = local_read_only(&store, &server, &binary).await;

    let thread = store.seed_empty_thread("/tmp/project").await;
    let id = NativeSessionId(thread.clone());
    let rw = read_write.read_history(&id, None, 50).await.unwrap();
    assert!(rw.complete);
    assert!(rw.messages.is_empty());
    assert_eq!(rw.head_cursor.as_ref().unwrap().0, "codex-empty");

    let ro = read_only.read_history(&id, None, 50).await;
    let ro = ro.unwrap_or_else(|error| {
        panic!("read-only history for an empty thread must be an empty page, got {error:?}")
    });
    assert!(ro.complete);
    assert!(ro.messages.is_empty());
    assert_eq!(ro.head_cursor, rw.head_cursor);

    let rw_watch = read_write
        .watch(
            &id,
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();
    let mut ro_watch = read_only
        .watch(
            &id,
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap_or_else(|error| {
            panic!("read-only watch for an empty thread must open, got {error:?}")
        });
    assert_eq!(ro_watch.baseline, rw_watch.baseline);

    // Once the thread materializes and its first turn completes, the read-only
    // observer projects the same committed messages as the read-write one.
    let turn = server.terminal_turn(&thread, "first prompt").await;
    server.complete_turn(&thread, &turn, "first answer").await;
    let rw = read_write.read_history(&id, None, 50).await.unwrap();
    let ro = read_only.read_history(&id, None, 50).await.unwrap();
    assert_eq!(ro.head_cursor, rw.head_cursor);
    assert_eq!(
        ro.messages
            .iter()
            .map(|message| message.message_id.clone())
            .collect::<Vec<_>>(),
        rw.messages
            .iter()
            .map(|message| message.message_id.clone())
            .collect::<Vec<_>>()
    );
    assert!(ro
        .messages
        .iter()
        .any(|message| message.text == "first prompt"));
    assert!(ro
        .messages
        .iter()
        .any(|message| message.text == "first answer"));

    // The read-only observer must also deliver the committed turn as a live
    // batch. The pinned 0.130.0 server has no working per-item history verb,
    // so an observer that asks for one never observes a populated thread.
    let batch = tokio::time::timeout(Duration::from_secs(9), ro_watch.events.recv())
        .await
        .expect("read-only watch must deliver the committed turn")
        .expect("read-only watch stream stays open");
    let SourceEvent::HistoryBatch { messages, .. } = batch else {
        panic!("expected a committed history batch, got {batch:?}");
    };
    let texts: Vec<&str> = messages
        .iter()
        .map(|message| message.text.as_str())
        .collect();
    assert!(
        texts.contains(&"first prompt") && texts.contains(&"first answer"),
        "read-only watch batch must carry the committed turn: {texts:?}"
    );
}

/// A server without the experimental turns list must still serve read-only
/// history through the `thread/read` fallback; asking only for the unsupported
/// experimental verb would fail the read instead of falling back.
#[tokio::test]
async fn read_only_history_falls_back_to_thread_read_without_experimental_list() {
    let _serial = ENV_LOCK.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    std::fs::create_dir_all(&store.home).unwrap();
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());

    let external = external_adapter(&store, &server.socket, &binary);
    let read_write = attach_connection(&external, &server.socket).await;
    let read_only = local_read_only(&store, &server, &binary).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    store
        .override_method(
            "thread/turns/list",
            Override::Error(
                -32600,
                "thread/turns/list requires experimentalApi capability".into(),
            ),
        )
        .await;

    let id = NativeSessionId(thread);
    let rw = read_write.read_history(&id, None, 50).await.unwrap();
    let ro = read_only.read_history(&id, None, 50).await.unwrap();
    let rw_ids: Vec<_> = rw
        .messages
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    let ro_ids: Vec<_> = ro
        .messages
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    assert_eq!(rw_ids, ro_ids);
    assert!(ro.messages.iter().any(|message| message.text == "seed"));
    assert_eq!(rw.head_cursor, ro.head_cursor);
}

/// A read-only polling watch reports one reset when its app-server source goes
/// away and then closes its stream. Keeping the sender alive forever made the
/// Hub keep the watch permit for a dead source.
#[tokio::test]
async fn read_only_watch_reports_reset_and_closes_after_source_disconnect() {
    let _serial = ENV_LOCK.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    std::fs::create_dir_all(&store.home).unwrap();
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let read_only = local_read_only(&store, &server, &binary).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = read_only
        .watch(
            &NativeSessionId(thread),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .expect("open read-only watch");

    server.force_disconnect().await;
    let reset = tokio::time::timeout(Duration::from_secs(9), watch.events.recv())
        .await
        .expect("read-only poll must notice the disconnect")
        .expect("watch stream must yield the reset before closing");
    assert!(
        matches!(reset, SourceEvent::HistoryReset { .. }),
        "expected a history reset for the disconnected source, got {reset:?}"
    );
    let closed = tokio::time::timeout(Duration::from_secs(2), watch.events.recv()).await;
    assert!(
        matches!(closed, Ok(None)),
        "read-only watch stream stayed open after reporting source disconnect: {closed:?}"
    );
}
