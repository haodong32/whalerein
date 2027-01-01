//! Manual acceptance probe: run the real ACP adapter against a real agent.
//!
//! This is not a test and it is not part of `./repo test`. It exists so a
//! reviewer can reproduce a real-agent acceptance run without writing throwaway
//! code: point it at any installed ACP agent binary and it performs the same
//! journey a Hub owner does, printing structural facts only (never prompt text,
//! agent output bodies or credentials).
//!
//! ```text
//! WHALEREIN_ACP_PROBE_BIN=/path/to/agent \
//! WHALEREIN_ACP_PROBE_ARGS=acp \
//! WHALEREIN_ACP_PROBE_CWD=/tmp \
//! WHALEREIN_ACP_PROBE_PROMPT="reply with the single word pong" \
//!   cargo run -p whalerein-hub-acp --example real_agent_probe
//! ```
//!
//! Set `WHALEREIN_ACP_PROBE_APPROVAL` to `allow` (the default), `reject` or
//! `none` to decide how a `session/request_permission` is answered during the
//! turn. `WHALEREIN_ACP_PROBE_ARGS` is a comma-separated list. `WHALEREIN_ACP_PROBE_PROMPT`
//! is optional: without it the probe stops after the inventory and create
//! attempt, which is enough to verify the handshake, capability decoding and
//! the authentication mapping of a signed-out agent.
//!
//! Set `WHALEREIN_ACP_PROBE_AGENTS_FILE` to a real `acp-agents.json` to drive
//! discovery through the owner configuration file instead of the synthetic
//! single entry; the probe then also proves the file loader against a real
//! agent.

use std::path::PathBuf;
use std::time::Duration;

#[allow(unused_imports)]
use whalerein_hub::adapter::AgentConnection as _;
use whalerein_hub::adapter::{AgentAdapter, CreateRequest};
use whalerein_hub::types::{
    Decision, ExecutionOutcome, Interests, LiveUpdate, NativeCommand, SourceEvent, TurnInput,
};
use whalerein_hub_acp::{AcpAdapter, AcpAgentEntry, AcpConfig};

const PROBE_SECONDS: Duration = Duration::from_secs(45);

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(binary) = env("WHALEREIN_ACP_PROBE_BIN").map(PathBuf::from) else {
        eprintln!("set WHALEREIN_ACP_PROBE_BIN to the agent executable");
        std::process::exit(2);
    };
    if !binary.is_file() {
        eprintln!("{} is not a file", binary.display());
        std::process::exit(2);
    }
    let args: Vec<String> = env("WHALEREIN_ACP_PROBE_ARGS")
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|arg| !arg.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let cwd = env("WHALEREIN_ACP_PROBE_CWD").map(PathBuf::from);
    let prompt = env("WHALEREIN_ACP_PROBE_PROMPT");
    let approval_mode = env("WHALEREIN_ACP_PROBE_APPROVAL").unwrap_or_else(|| "allow".to_string());
    let agents_file = env("WHALEREIN_ACP_PROBE_AGENTS_FILE").map(PathBuf::from);

    let entry = AcpAgentEntry {
        id: "probe".into(),
        label: "Probe agent".into(),
        command: binary.clone(),
        args: args.clone(),
        cwd: cwd.clone(),
        env: Default::default(),
        builtin: false,
    };
    let adapter = AcpAdapter::new(AcpConfig {
        // When a real agent file is supplied, discovery must come from it and
        // the synthetic entry stays out of the way.
        entries: if agents_file.is_some() {
            Vec::new()
        } else {
            vec![entry]
        },
        agents_file: agents_file.clone(),
        cwd: cwd.clone(),
        launch_timeout: Duration::from_secs(30),
        request_timeout: Duration::from_secs(30),
        load_timeout: Duration::from_secs(60),
        prompt_timeout: Some(Duration::from_secs(120)),
        ..AcpConfig::default()
    });

    println!("binary: {}", binary.display());
    println!("args: {args:?}");
    println!(
        "agents_file: {}",
        agents_file
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "-".to_string())
    );

    let candidates = adapter.discover().await?;
    println!("discover: {} candidate(s)", candidates.len());
    let Some(candidate) = candidates.first() else {
        println!("RESULT: no candidate (the agent is not launchable)");
        return Ok(());
    };
    println!(
        "candidate: product={} profile={} install={:?} live={}",
        candidate.product, candidate.profile, candidate.install, candidate.live
    );

    let attached = match adapter.attach(candidate).await {
        Ok(attached) => attached,
        Err(error) => {
            println!("attach failed: {error}");
            println!("RESULT: handshake refused");
            return Ok(());
        }
    };
    let connection = attached.connection.as_ref();
    println!(
        "attach: incarnation={} label={} live={}",
        attached.identity.incarnation,
        attached.identity.label,
        connection.probe_live().await
    );
    let mut capabilities: Vec<&str> = attached
        .capabilities
        .iter()
        .map(|kind| kind.wire_code())
        .collect();
    capabilities.sort_unstable();
    println!("capabilities: {capabilities:?}");
    let mut features = attached.features.names();
    features.sort_unstable();
    println!("features: {features:?}");

    match connection.list_sessions(None).await {
        Ok(page) => println!(
            "list_sessions: {} session(s), completeness={:?}",
            page.sessions.len(),
            page.completeness
        ),
        Err(error) => println!("list_sessions failed: {error}"),
    }

    let created = connection
        .create_session(CreateRequest {
            request_id: "probe-create".into(),
            preferred_session: None,
            cwd: cwd.as_ref().map(|path| path.display().to_string()),
            workspace: None,
            preset: None,
        })
        .await;
    let session = match created {
        Ok(created) => {
            println!(
                "create_session: id_prefix={} title_bytes={}",
                created.native_id.0.chars().take(4).collect::<String>(),
                created.title.len()
            );
            Some(created.native_id)
        }
        Err(error) => {
            println!("create_session failed: {error}");
            None
        }
    };

    let Some(session) = session else {
        println!("RESULT: handshake and inventory verified; the agent cannot create a session");
        return Ok(());
    };
    let Some(prompt) = prompt else {
        println!("RESULT: session created; set WHALEREIN_ACP_PROBE_PROMPT for a turn");
        return Ok(());
    };

    let mut watch = connection
        .watch(
            &session,
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await?;
    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "probe-send".into(),
            session: session.clone(),
            input: TurnInput::Text(prompt),
        })
        .await?;
    match &outcome {
        ExecutionOutcome::Confirmed(receipt) => println!(
            "send: confirmed, message_id_present={}",
            receipt.message_id.is_some()
        ),
        other => println!("send: {other:?}"),
    }

    let deadline = tokio::time::Instant::now() + PROBE_SECONDS;
    let mut text_chars = 0usize;
    let mut reasoning_chars = 0usize;
    let mut tool_cards = 0usize;
    let mut approvals = 0usize;
    let mut committed: Option<bool> = None;
    let mut history_batches = 0usize;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline - tokio::time::Instant::now();
        let Ok(Some(event)) = tokio::time::timeout(remaining, watch.events.recv()).await else {
            break;
        };
        match event {
            SourceEvent::Live { update, .. } => match update {
                LiveUpdate::Delta { text, kind, .. } => {
                    if kind == whalerein_hub::types::LiveBlockKind::Text {
                        text_chars += text.chars().count();
                    } else {
                        reasoning_chars += text.chars().count();
                    }
                }
                LiveUpdate::Ended {
                    committed: ended, ..
                } => {
                    committed = Some(ended);
                    break;
                }
                _ => {}
            },
            SourceEvent::HistoryBatch { messages, .. } => {
                history_batches += 1;
                tool_cards += messages
                    .iter()
                    .filter(|message| message.role == "tool")
                    .count();
            }
            SourceEvent::ApprovalRequested(request) => {
                approvals += 1;
                println!(
                    "approval: call={} tool_bytes={}",
                    request.call_id,
                    request.tool_name.len()
                );
                let decision = match approval_mode.as_str() {
                    "allow" => Some(Decision::Approve),
                    "reject" => Some(Decision::Reject),
                    _ => None,
                };
                if let Some(decision) = decision {
                    match connection.resolve_approval(&request, decision).await {
                        Ok(outcome) => {
                            println!("approval reply: confirmed={}", outcome.is_confirmed())
                        }
                        Err(error) => println!("approval reply failed: {error}"),
                    }
                }
            }
            SourceEvent::Gap { .. } => {}
            _ => {}
        }
    }
    println!(
        "turn: history_batches={history_batches} tool_cards={tool_cards} \
         approvals={approvals} live_text_chars={text_chars} \
         live_reasoning_chars={reasoning_chars} ended_committed={committed:?}"
    );
    match committed {
        Some(true) => println!("RESULT: real turn verified"),
        Some(false) => println!("RESULT: real turn ended without commitment"),
        None => println!("RESULT: real turn produced no sealing event before the deadline"),
    }
    Ok(())
}
