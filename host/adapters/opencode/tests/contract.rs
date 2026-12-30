#![cfg(unix)]
//! Cross-process Rust ↔ JS App Server Protocol v1 contract tests.
//!
//! Spawns the real `host/plugins/opencode-app-server` Node plugin over a real
//! Unix socket and drives it exclusively through the real Rust
//! `OpencodeAdapter` (`AgentAdapter` + `AgentConnection`) along real user
//! journeys: discovery, multi-workspace aggregation, watch + send + streaming
//! + incremental history catch-up, remote tool approval, and model selection.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use tokio::time::timeout;
use whalerein_hub::{
    AgentAdapter, Decision, ExecutionOutcome, HistoryBlock, HistoryCursor, HistoryMessage,
    Interests, LiveUpdate, NativeCommand, NativeSessionId, SourceEvent, TurnInput,
};
use whalerein_hub_opencode::{config, OpencodeAdapter};

struct HarnessProcess {
    child: Child,
    alpha_dir: String,
    beta_dir: String,
    _temp: tempfile::TempDir,
    run_dir: PathBuf,
    home_dir: PathBuf,
    bundle_dir: PathBuf,
}

impl HarnessProcess {
    fn spawn() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("wr-oc-contract-")
            .tempdir_in("/tmp")
            .expect("create tempdir");
        let base = temp.path().canonicalize().expect("canonicalize tempdir");
        let run_dir = base.join("run");
        let config_home = base.join("config");
        let home_dir = config_home.join("opencode");
        let workspace_root = base.join("workspaces");
        let bundle_dir = base.join("bundle");
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&workspace_root).unwrap();
        std::fs::create_dir_all(&bundle_dir).unwrap();

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..");
        let harness = repo_root
            .join("host")
            .join("plugins")
            .join("opencode-app-server")
            .join("test")
            .join("contract-harness.mjs");

        let mut child = Command::new("node")
            .arg(&harness)
            .env("WR_CONTRACT_RUN_DIR", &run_dir)
            .env("WR_CONTRACT_CONFIG_HOME", &config_home)
            .env("WR_CONTRACT_WORKSPACE_ROOT", &workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn node contract harness");

        let stdout = child.stdout.take().expect("harness stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .expect("read READY line from harness");
        let payload = line
            .strip_prefix("READY ")
            .unwrap_or_else(|| panic!("unexpected harness banner: {line:?}"));
        let info: serde_json::Value =
            serde_json::from_str(payload.trim()).expect("parse READY payload");

        Self {
            child,
            alpha_dir: info["alphaDir"].as_str().unwrap().to_string(),
            beta_dir: info["betaDir"].as_str().unwrap().to_string(),
            _temp: temp,
            run_dir,
            home_dir,
            bundle_dir,
        }
    }
}

impl Drop for HarnessProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn message_text(message: &HistoryMessage) -> String {
    message
        .blocks
        .iter()
        .filter_map(|block| match block {
            HistoryBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_opencode_plugin_satisfies_product_journeys_over_rust_adapter() {
    let harness = HarnessProcess::spawn();
    let adapter = OpencodeAdapter::with_runtime(
        config(&harness.bundle_dir).with_product_home(&harness.home_dir),
        Some(harness.run_dir.clone()),
    )
    .expect("construct OpencodeAdapter");

    // Journey 1: Two workspaces in one OpenCode process appear as ONE local
    // agent and aggregate sessions with each workspace's exact cwd.
    let candidates = adapter.discover().await.expect("discover");
    let live_candidates: Vec<_> = candidates.into_iter().filter(|c| c.live).collect();
    assert_eq!(
        live_candidates.len(),
        1,
        "two workspaces in one OpenCode process must appear as a single live agent"
    );
    assert_eq!(live_candidates[0].profile, "Local");

    let attached = adapter
        .attach(&live_candidates[0])
        .await
        .expect("attach to live opencode-app-server");
    let conn = attached.connection;

    let page = conn.list_sessions(None).await.expect("list_sessions");
    assert_eq!(page.sessions.len(), 2);
    let greeting = page
        .sessions
        .iter()
        .find(|s| s.native_id.0 == "ses_greeting")
        .expect("ses_greeting present");
    let beta = page
        .sessions
        .iter()
        .find(|s| s.native_id.0 == "ses_beta")
        .expect("ses_beta present");
    assert_eq!(greeting.cwd.as_deref(), Some(harness.alpha_dir.as_str()));
    assert_eq!(beta.cwd.as_deref(), Some(harness.beta_dir.as_str()));

    // Journey 2: Open session, read initial history, watch, send a message,
    // receive live streaming deltas + settled history, and catch up using the
    // exact watch cursors without protocol/guard errors or empty replies.
    let session_id = NativeSessionId("ses_greeting".into());
    let initial = conn
        .read_history(&session_id, None, 50)
        .await
        .expect("initial read_history");
    assert_eq!(initial.messages.len(), 2);
    assert_eq!(message_text(&initial.messages[0]), "你好");
    assert_eq!(
        message_text(&initial.messages[1]),
        "你好！有什么我可以帮你的吗？"
    );

    let mut watch = conn
        .watch(
            &session_id,
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .expect("open session watch");

    // Opening HistoryBatch establishes the baseline cursor for incremental reads.
    let opening_cursor: HistoryCursor = timeout(Duration::from_secs(3), async {
        loop {
            match watch.events.recv().await.expect("watch channel open") {
                SourceEvent::HistoryBatch { cursor, .. } => break cursor,
                SourceEvent::HistoryReset { reason, .. } => {
                    panic!("unexpected HistoryReset on watch open: {reason}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("opening HistoryBatch timed out");

    let send_outcome = conn
        .execute(NativeCommand::Send {
            request_id: "req_greet_1".into(),
            session: session_id.clone(),
            input: TurnInput::Text("请回复".into()),
        })
        .await
        .expect("send message");
    assert!(
        matches!(send_outcome, ExecutionOutcome::Confirmed(_)),
        "expected Confirmed send outcome, got {send_outcome:?}"
    );

    let mut streamed_text = String::new();
    let mut latest_batch_cursor: Option<HistoryCursor> = None;
    let mut saw_settled_assistant = false;
    let mut saw_idle = false;

    timeout(Duration::from_secs(5), async {
        while !(saw_settled_assistant && saw_idle) {
            match watch.events.recv().await.expect("watch channel open") {
                SourceEvent::Live {
                    update: LiveUpdate::Delta { text, .. },
                    ..
                } => {
                    streamed_text.push_str(&text);
                }
                SourceEvent::HistoryBatch {
                    messages, cursor, ..
                } => {
                    latest_batch_cursor = Some(cursor);
                    if messages
                        .iter()
                        .any(|m| message_text(m).contains("已收到，一切正常。"))
                    {
                        saw_settled_assistant = true;
                    }
                }
                SourceEvent::RunPhaseChanged { running: false, .. } => {
                    saw_idle = true;
                }
                SourceEvent::HistoryReset { reason, .. } => {
                    panic!("unexpected HistoryReset during normal turn: {reason}")
                }
                SourceEvent::Gap { reason, .. } => {
                    panic!("unexpected Gap during normal turn: {reason}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("turn streaming and settlement timed out");

    assert_eq!(streamed_text, "已收到，一切正常。");
    let head_cursor = latest_batch_cursor.expect("settled HistoryBatch cursor");

    // Incremental catch-up using the exact watch cursors (this is the exact
    // Hub/Core contract that previously failed with `snapshot_required` loops).
    let catchup = conn
        .read_history_at(&session_id, Some(opening_cursor), Some(head_cursor), 50)
        .await
        .expect("incremental read_history_at with watch cursors must succeed");
    let catchup_texts: Vec<String> = catchup.messages.iter().map(message_text).collect();
    assert_eq!(
        catchup_texts,
        vec!["请回复".to_string(), "已收到，一切正常。".to_string()]
    );

    // Full reload must also match chronologically with zero empty replies.
    let reloaded = conn
        .read_history(&session_id, None, 50)
        .await
        .expect("full reload read_history");
    let reloaded_texts: Vec<String> = reloaded.messages.iter().map(message_text).collect();
    assert_eq!(
        reloaded_texts,
        vec![
            "你好".to_string(),
            "你好！有什么我可以帮你的吗？".to_string(),
            "请回复".to_string(),
            "已收到，一切正常。".to_string(),
        ]
    );

    // Journey 3: Remote tool approval from phone unblocks the turn and produces
    // the post-approval assistant reply.
    let approval_send = conn
        .execute(NativeCommand::Send {
            request_id: "req_approve_1".into(),
            session: session_id.clone(),
            input: TurnInput::Text("运行命令".into()),
        })
        .await
        .expect("send approval-triggering prompt");
    assert!(approval_send.is_confirmed());

    let approval_req = timeout(Duration::from_secs(5), async {
        loop {
            match watch.events.recv().await.expect("watch channel open") {
                SourceEvent::ApprovalRequested(req) => break req,
                SourceEvent::HistoryReset { reason, .. } => {
                    panic!("unexpected HistoryReset awaiting approval: {reason}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("ApprovalRequested timed out");
    assert_eq!(approval_req.tool_name, "bash");

    let listed_approvals = conn
        .approvals(Some(&session_id))
        .await
        .expect("list pending approvals");
    assert_eq!(listed_approvals.len(), 1);
    assert_eq!(listed_approvals[0].native_id, approval_req.native_id);

    let resolve_outcome = conn
        .resolve_approval(&approval_req, Decision::Approve)
        .await
        .expect("resolve approval");
    assert!(
        resolve_outcome.is_confirmed(),
        "expected Confirmed approval outcome, got {resolve_outcome:?}"
    );

    let mut saw_resolved = false;
    let mut saw_post_approval_reply = false;
    timeout(Duration::from_secs(5), async {
        while !(saw_resolved && saw_post_approval_reply) {
            match watch.events.recv().await.expect("watch channel open") {
                SourceEvent::ApprovalResolved { native_id }
                    if native_id == approval_req.native_id =>
                {
                    saw_resolved = true;
                }
                SourceEvent::HistoryBatch { messages, .. }
                    if messages
                        .iter()
                        .any(|m| message_text(m).contains("命令执行完成")) =>
                {
                    saw_post_approval_reply = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("post-approval completion timed out");

    let remaining_approvals = conn
        .approvals(Some(&session_id))
        .await
        .expect("list approvals after resolve");
    assert!(remaining_approvals.is_empty());

    // Journey 4: Model catalog + switching works end-to-end.
    let catalog = conn.models(&session_id).await.expect("models catalog");
    assert!(!catalog.groups.is_empty());
    let set_model = conn
        .execute(NativeCommand::SetModel {
            session: session_id.clone(),
            model: "fake/other-model".into(),
            effort: None,
        })
        .await
        .expect("switch model");
    assert!(
        set_model.is_confirmed(),
        "expected Confirmed model switch, got {set_model:?}"
    );
}
