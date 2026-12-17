//! Read-only local Codex sources must project the same committed history as
//! managed read-write connections over the same store.

#![cfg(unix)]

mod support;

use std::sync::Arc;

use support::*;
use whalerein_hub::types::NativeSessionId;
use whalerein_hub_codex::AgentAdapter;

#[tokio::test]
async fn committed_history_excludes_in_progress_turns_for_read_write_and_read_only() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    std::fs::create_dir_all(&store.home).unwrap();
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());

    let external = external_adapter(&store, &server.socket, &binary);
    let read_write = attach_connection(&external, &server.socket).await;

    // A local Codex source is discovered through the user's CODEX_HOME and
    // private app-server socket. This test binary is its own process, so the
    // process environment only affects this test.
    std::env::set_var("CODEX_HOME", &store.home);
    std::env::set_var("WHALEREIN_CODEX_SOCKET", &server.socket);
    let local = external_adapter(&store, &server.socket, &binary).with_local_profile();
    let candidate = local
        .discover()
        .await
        .expect("local discovery")
        .into_iter()
        .find(|candidate| candidate.profile == "local")
        .expect("local Codex candidate");
    let read_only = local
        .attach(&candidate)
        .await
        .expect("attach read-only local Codex")
        .connection;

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
