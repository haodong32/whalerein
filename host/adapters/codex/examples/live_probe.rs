//! Read-only probe of a real Codex App Server.
//!
//! Usage: `cargo run -p whalerein-hub-codex --example live_probe -- <codex> <state-dir>`
//! The state directory is used as an isolated `CODEX_HOME`.

use whalerein_hub::adapter::AgentAdapter;
use whalerein_hub_codex::{CodexAdapter, CodexAdapterConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let binary = args.next().ok_or("missing codex binary")?;
    let state = args.next().ok_or("missing state directory")?;
    let adapter = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(binary.into()),
        data_root: Some(state.into()),
        ..Default::default()
    });
    let candidates = adapter.discover().await?;
    println!("candidates={}", candidates.len());
    for candidate in candidates {
        println!(
            "candidate label={} live={} descriptor={} store={:?}",
            candidate.label, candidate.live, candidate.endpoint.descriptor, candidate.store
        );
        match adapter.attach(&candidate).await {
            Ok(attached) => {
                println!(
                    "attached instance={} incarnation={}",
                    attached.identity.registration, attached.identity.incarnation
                );
                match attached.connection.list_sessions(None).await {
                    Ok(page) => println!(
                        "sessions={} next={:?}",
                        page.sessions.len(),
                        page.next_cursor
                    ),
                    Err(error) => println!("list_sessions rejected: {error}"),
                }
                match attached
                    .connection
                    .create_session(whalerein_hub::adapter::CreateRequest {
                        request_id: format!("probe-{}", std::process::id()),
                        cwd: Some("/tmp/wr-codex-live/workspace".into()),
                        workspace: None,
                        preset: None,
                    })
                    .await
                {
                    Ok(created) => {
                        println!("created={} title={}", created.native_id.0, created.title);
                        match attached.connection.read_state(&created.native_id).await {
                            Ok(state) => println!("state={state:?}"),
                            Err(error) => println!("read_state rejected: {error}"),
                        }
                    }
                    Err(error) => println!("create rejected: {error}"),
                }
                if let Ok(page) = attached.connection.list_sessions(None).await {
                    println!("sessions_after={}", page.sessions.len());
                }
            }
            Err(error) => println!("attach rejected: {error}"),
        }
    }
    Ok(())
}
