//! Manual live-instance probe for the DSH App Server.
//!
//! ```text
//! WHALEREIN_DSH_HOME=/tmp/dsh-home \
//!   cargo run -p whalerein-hub-dsh --example live_dsh -- /path/to/bundle
//! ```
//!
//! Discovers and attaches to the DSH App Server for an isolated DSH home.

use std::env;

use whalerein_hub::{AgentAdapter, NativeSessionId};

use whalerein_hub_dsh::{DshAdapter, DshConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let home = env::var("WHALEREIN_DSH_HOME")?;
    let bundle = env::args()
        .nth(1)
        .unwrap_or_else(|| "host/plugins/dsh-app-server".into());
    let adapter = DshAdapter::new(DshConfig::new(bundle).with_dsh_home(&home))?;
    let candidates = adapter.discover().await?;
    println!("discovered {} candidate(s)", candidates.len());
    for candidate in &candidates {
        println!(
            "  label={:?} live={} install={:?} key={}",
            candidate.label, candidate.live, candidate.install, candidate.registration_key
        );
    }
    let Some(candidate) = candidates.iter().find(|candidate| candidate.live) else {
        println!("no live DSH App Server found");
        return Ok(());
    };
    let attached = adapter.attach(candidate).await?;
    println!(
        "attached registration={} incarnation={} capabilities={}",
        attached.identity.registration,
        attached.identity.incarnation,
        attached.capabilities.len()
    );
    let sessions = attached.connection.list_sessions(None).await?;
    println!(
        "session/list: {} session(s), completeness={:?}",
        sessions.sessions.len(),
        sessions.completeness
    );
    for session in sessions.sessions {
        let state = attached.connection.read_state(&session.native_id).await?;
        println!(
            "  session={} title={:?} phase={} model={:?}",
            session.native_id.0, session.title, state.phase, state.selected_model
        );
        let history = attached
            .connection
            .read_history(&NativeSessionId(session.native_id.0), None, 10)
            .await?;
        println!(
            "  history: {} message(s), complete={}",
            history.messages.len(),
            history.complete
        );
    }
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
    println!("session/create: {}", created.native_id.0);
    let after = attached.connection.list_sessions(None).await?;
    println!(
        "session/list after create: {} session(s)",
        after.sessions.len()
    );
    let catalog = attached
        .connection
        .models(&NativeSessionId(String::new()))
        .await?;
    println!(
        "session/modelCatalog: {} model(s)",
        catalog
            .groups
            .iter()
            .map(|group| group.models.len())
            .sum::<usize>()
    );
    Ok(())
}
