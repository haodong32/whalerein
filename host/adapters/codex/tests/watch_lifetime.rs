//! A per-session Codex watch must end when the native RPC connection it was
//! opened on closes, even while another owner keeps the adapter connection
//! alive. Otherwise the Hub keeps the watch permit and reports stale focus.

// The fake App Server binds a Unix socket, so this case runs on unix only.
#![cfg(unix)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use support::*;
use whalerein_hub::types::{Interests, NativeSessionId};

#[tokio::test]
async fn per_session_watch_ends_when_the_rpc_connection_closes() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
        .watch(
            &NativeSessionId(thread),
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .expect("open per-session watch");

    // Keep `connection` alive, as the registry can while it discovers or
    // attaches a replacement. The native RPC closes independently.
    server.force_disconnect().await;
    let next = tokio::time::timeout(Duration::from_secs(2), watch.events.recv()).await;
    assert!(
        matches!(next, Ok(None)),
        "watch stream did not close after the Codex RPC closed: {next:?}"
    );
    drop(connection);
}
