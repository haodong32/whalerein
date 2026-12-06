//! Manual same-store probe for two Codex App Servers.
//!
//! ```text
//! cargo run -p whalerein-hub-codex --example shared_store -- \
//!   /tmp/codex-shared/a/app.sock /tmp/codex-shared/b/app.sock \
//!   /tmp/codex-shared/home
//! ```
//!
//! Both endpoints serve one persistent data root. The probe creates a thread on
//! A and then asks B to list it and read it by known id, printing the scope
//! evidence each connection reports.

use std::path::{Path, PathBuf};

use whalerein_hub::AgentAdapter;
use whalerein_hub_codex::{CodexAdapter, CodexAdapterConfig, ExternalEndpoint};

fn endpoint(label: &str, socket: &str, home: &Path) -> ExternalEndpoint {
    ExternalEndpoint {
        label: label.into(),
        descriptor: format!("unix:{socket}"),
        data_root: home.to_path_buf(),
        store_id: None,
        opt_in: false,
        expected_account: None,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let socket_a = args.next().expect("socket a");
    let socket_b = args.next().expect("socket b");
    let home = PathBuf::from(args.next().expect("codex home"));

    let adapter = CodexAdapter::new(CodexAdapterConfig {
        label: "shared".into(),
        externals: vec![
            endpoint("A", &socket_a, &home),
            endpoint("B", &socket_b, &home),
        ],
        ..Default::default()
    });
    let candidates = adapter.discover().await?;
    for candidate in &candidates {
        println!(
            "candidate label={} live={} store={:?}",
            candidate.label, candidate.live, candidate.store
        );
    }
    let attach = |label: &'static str| {
        let adapter = &adapter;
        async move {
            let candidate = adapter
                .discover()
                .await
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.label == label && candidate.live)
                .expect("live candidate");
            adapter.attach(&candidate).await.expect("attach")
        }
    };
    let a = attach("A").await;
    let b = attach("B").await;
    println!(
        "A store={:?} B store={:?}",
        a.identity.store, b.identity.store
    );

    let created = a
        .connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "shared-create".into(),
            preferred_session: None,
            cwd: Some("/tmp".into()),
            workspace: None,
            preset: None,
        })
        .await?;
    println!("A created {}", created.native_id.0);

    let listed = b.connection.list_sessions(None).await?;
    println!(
        "B list complete={:?} sessions={}",
        listed.completeness,
        listed.sessions.len()
    );
    for session in &listed.sessions {
        println!(
            "  B sees native={} title={:?} scope_proved={} verified_target={}",
            session.native_id.0,
            session.title,
            session.scope.proved_membership,
            session.verified_target
        );
    }
    match b
        .connection
        .read_history(&created.native_id, None, 10)
        .await
    {
        Ok(history) => println!(
            "B read known id: messages={} complete={}",
            history.messages.len(),
            history.complete
        ),
        Err(error) => println!("B read known id rejected: {error}"),
    }
    Ok(())
}
