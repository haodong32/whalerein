//! Connection lifecycle: dropping a live source connection must detach from
//! the native App Server without leaking the JSON-RPC reader/writer tasks.

// The fake App Server binds a Unix socket, so these cases run on unix only.
#![cfg(unix)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use support::*;

#[tokio::test]
async fn dropping_a_connection_detaches_from_the_app_server() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;
    assert_eq!(server.client_count().await, 1);

    drop(connection);

    // `AgentConnection` documents that dropping a live connection detaches;
    // it must not keep the App Server socket open behind a leaked reader task.
    let mut detached = false;
    for _ in 0..100 {
        if server.client_count().await == 0 {
            detached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        detached,
        "dropping the connection left {} client(s) attached to the App Server",
        server.client_count().await
    );
}
