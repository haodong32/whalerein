//! Manual live probe for the Codex connector.
//!
//! ```text
//! cargo run -p whalerein-hub-codex --example live -- \
//!   /tmp/codex-live/run/app.sock /tmp/codex-live/home
//! ```
//!
//! It attaches to an explicitly configured App Server over its Unix socket,
//! reads the session inventory and model catalog, and starts and interrupts a
//! thread when the server can serve one. Tokens and account details are never
//! printed.

use std::path::PathBuf;

use whalerein_hub::AgentAdapter;
use whalerein_hub_codex::{CodexAdapter, CodexAdapterConfig, ExternalEndpoint};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let socket = args.next().expect("socket path");
    let home = PathBuf::from(args.next().expect("codex home"));
    let adapter = CodexAdapter::new(CodexAdapterConfig {
        label: "Codex live".into(),
        externals: vec![ExternalEndpoint {
            label: "Codex live".into(),
            descriptor: format!("unix:{socket}"),
            data_root: home,
            store_id: None,
            opt_in: false,
            expected_account: None,
        }],
        ..Default::default()
    });
    let candidates = adapter.discover().await?;
    println!("discovered {} candidate(s)", candidates.len());
    for candidate in &candidates {
        println!(
            "  label={:?} live={} install={:?}",
            candidate.label, candidate.live, candidate.install
        );
    }
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.live)
        .ok_or("no live candidate")?;
    let attached = adapter.attach(candidate).await?;
    println!(
        "attached registration={} incarnation={} capabilities={}",
        attached.identity.registration,
        attached.identity.incarnation,
        attached.capabilities.len()
    );
    let sessions = attached.connection.list_sessions(None).await?;
    println!(
        "thread/list: {} session(s), completeness={:?}",
        sessions.sessions.len(),
        sessions.completeness
    );
    let created = attached
        .connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "live-create".into(),
            preferred_session: None,
            cwd: Some("/tmp".into()),
            workspace: None,
            preset: None,
        })
        .await?;
    println!("thread/start: created {}", created.native_id.0);
    let after = attached.connection.list_sessions(None).await?;
    println!(
        "thread/list after create: {} session(s)",
        after.sessions.len()
    );
    let history = attached
        .connection
        .read_history(&created.native_id, None, 20)
        .await?;
    println!(
        "history: {} message(s), complete={}",
        history.messages.len(),
        history.complete
    );
    let models = attached
        .connection
        .models(&whalerein_hub::NativeSessionId(String::new()))
        .await?;
    println!("model/list: {} model(s)", models.groups[0].models.len());
    for model in models.groups[0].models.iter().take(3) {
        println!("  model={} efforts={:?}", model.id, model.efforts);
    }
    Ok(())
}
