//! Live probe of a real Codex App Server through the default lazy stdio start.
//!
//! Usage: `cargo run -p whalerein-hub-codex --example live_probe -- <codex> <codex-home>`
//! The home directory is used as `CODEX_HOME`; the process starts on attach and
//! stops when the example exits.

use whalerein_hub::adapter::AgentAdapter;
use whalerein_hub_codex::{CodexAdapter, CodexAdapterConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let binary = args.next().ok_or("missing codex binary")?;
    let home = args.next().ok_or("missing codex home")?;
    let adapter = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(binary.into()),
        codex_home: Some(home.into()),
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
                        preferred_session: None,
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
                        match attached.connection.models(&created.native_id).await {
                            Ok(catalog) => {
                                println!("models={}", catalog.groups[0].models.len());
                                for model in &catalog.groups[0].models {
                                    println!("model id={} label={}", model.id, model.label);
                                }
                                if let Some(model) = catalog.groups[0].models.get(1) {
                                    let outcome = attached
                                        .connection
                                        .execute(whalerein_hub_codex::NativeCommand::SetModel {
                                            session: created.native_id.clone(),
                                            model: model.id.clone(),
                                            effort: None,
                                        })
                                        .await;
                                    println!("set_model={outcome:?}");
                                    if let Ok(state) =
                                        attached.connection.read_state(&created.native_id).await
                                    {
                                        println!("state_after_model={state:?}");
                                    }
                                }
                            }
                            Err(error) => println!("models rejected: {error}"),
                        }
                        match attached
                            .connection
                            .execute(whalerein_hub_codex::NativeCommand::Fork {
                                session: created.native_id.clone(),
                                from_turn: None,
                            })
                            .await
                        {
                            Ok(whalerein_hub_codex::ExecutionOutcome::Confirmed(receipt)) => {
                                println!("fork child={}", receipt.native_receipt);
                                let child = whalerein_hub_codex::NativeSessionId(
                                    receipt.native_receipt.clone(),
                                );
                                match attached.connection.read_state(&child).await {
                                    Ok(state) => println!("child_state={state:?}"),
                                    Err(error) => println!("child_state rejected: {error}"),
                                }
                                match attached.connection.read_history(&child, None, 20).await {
                                    Ok(page) => {
                                        println!("child_history={}", page.messages.len())
                                    }
                                    Err(error) => println!("child_history rejected: {error}"),
                                }
                            }
                            Ok(other) => println!("fork rejected: {other:?}"),
                            Err(error) => println!("fork failed: {error}"),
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
