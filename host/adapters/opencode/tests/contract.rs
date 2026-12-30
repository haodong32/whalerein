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
use whalerein_hub::question::BatchAnswerItem;
use whalerein_hub::{
    ActivityEvent, AgentAdapter, CreateRequest, Decision, ExecutionOutcome, HistoryBlock,
    HistoryCursor, HistoryMessage, Interests, LiveUpdate, NativeCommand, NativeSessionId,
    SourceEvent, TurnInput,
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
    let send_receipt = match send_outcome {
        ExecutionOutcome::Confirmed(receipt) => receipt,
        other => panic!("expected Confirmed send outcome, got {other:?}"),
    };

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
    assert_eq!(
        send_receipt.message_id.as_deref(),
        Some(catchup.messages[0].message_id.as_str()),
        "send receipt message_id must equal committed user message_id so Core never duplicates user bubbles"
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

    // Journey 5: Backward history pagination (scroll up) returns all 6
    // messages across 3 pages with zero duplicates, gaps, or protocol errors.
    let page1 = conn
        .read_history(&session_id, None, 2)
        .await
        .expect("backward page 1");
    assert!(!page1.complete);
    let cut = page1.head_cursor.clone();
    let cursor1 = page1.next_cursor.clone().expect("page 1 next_cursor");
    let page2 = conn
        .read_history_at(&session_id, Some(cursor1), cut.clone(), 2)
        .await
        .expect("backward page 2");
    assert!(!page2.complete);
    let cursor2 = page2.next_cursor.clone().expect("page 2 next_cursor");
    let page3 = conn
        .read_history_at(&session_id, Some(cursor2), cut, 2)
        .await
        .expect("backward page 3");
    assert!(page3.complete);
    assert!(page3.next_cursor.is_none());

    let stitched: Vec<String> = page3
        .messages
        .iter()
        .chain(page2.messages.iter())
        .chain(page1.messages.iter())
        .map(message_text)
        .collect();
    assert_eq!(
        stitched,
        vec![
            "你好".to_string(),
            "你好！有什么我可以帮你的吗？".to_string(),
            "请回复".to_string(),
            "已收到，一切正常。".to_string(),
            "运行命令".to_string(),
            "命令执行完成".to_string(),
        ]
    );

    // Journey 6: Background activity stream + rejecting a tool approval.
    let mut activity = conn
        .watch_activity()
        .await
        .expect("open background activity watch");

    let reject_send = conn
        .execute(NativeCommand::Send {
            request_id: "req_reject_1".into(),
            session: session_id.clone(),
            input: TurnInput::Text("运行危险命令".into()),
        })
        .await
        .expect("send rejectable approval prompt");
    assert!(reject_send.is_confirmed());

    let reject_req = timeout(Duration::from_secs(5), async {
        loop {
            if let SourceEvent::ApprovalRequested(req) =
                watch.events.recv().await.expect("watch channel open")
            {
                break req;
            }
        }
    })
    .await
    .expect("second ApprovalRequested timed out");

    let reject_outcome = conn
        .resolve_approval(&reject_req, Decision::Reject)
        .await
        .expect("reject approval");
    assert!(reject_outcome.is_confirmed());

    let mut saw_reject_resolved = false;
    let mut saw_reject_reply = false;
    timeout(Duration::from_secs(5), async {
        while !(saw_reject_resolved && saw_reject_reply) {
            match watch.events.recv().await.expect("watch channel open") {
                SourceEvent::ApprovalResolved { native_id }
                    if native_id == reject_req.native_id =>
                {
                    saw_reject_resolved = true;
                }
                SourceEvent::HistoryBatch { messages, .. }
                    if messages
                        .iter()
                        .any(|m| message_text(m).contains("命令已取消")) =>
                {
                    saw_reject_reply = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("post-rejection completion timed out");
    assert!(conn
        .approvals(Some(&session_id))
        .await
        .expect("approvals after reject")
        .is_empty());

    let mut saw_activity_started = false;
    let mut saw_activity_attention = false;
    let mut saw_activity_ended = false;
    timeout(Duration::from_secs(5), async {
        while !(saw_activity_started && saw_activity_attention && saw_activity_ended) {
            match activity.recv().await.expect("activity channel open") {
                ActivityEvent::RunPhaseChanged {
                    session,
                    running: true,
                } if session == session_id => {
                    saw_activity_started = true;
                }
                ActivityEvent::AttentionChanged { session } if session == session_id => {
                    saw_activity_attention = true;
                }
                ActivityEvent::TurnEnded {
                    session,
                    committed: true,
                } if session == session_id => {
                    saw_activity_ended = true;
                }
                ActivityEvent::Gap { reason } => {
                    panic!("unexpected activity Gap: {reason}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("background activity events timed out");

    // Journey 7: Interrupting an active turn stops generation cleanly.
    let long_send = conn
        .execute(NativeCommand::Send {
            request_id: "req_interrupt_1".into(),
            session: session_id.clone(),
            input: TurnInput::Text("长任务".into()),
        })
        .await
        .expect("send long-running prompt");
    assert!(long_send.is_confirmed());

    timeout(Duration::from_secs(5), async {
        loop {
            match watch.events.recv().await.expect("watch channel open") {
                SourceEvent::Live {
                    update: LiveUpdate::Delta { text, .. },
                    ..
                } if text.contains("正在处理") => break,
                _ => {}
            }
        }
    })
    .await
    .expect("long-running delta timed out");

    let interrupt_outcome = conn
        .execute(NativeCommand::Interrupt {
            session: session_id.clone(),
            turn: None,
        })
        .await
        .expect("interrupt active turn");
    assert!(
        interrupt_outcome.is_confirmed(),
        "expected Confirmed interrupt outcome, got {interrupt_outcome:?}"
    );

    timeout(Duration::from_secs(5), async {
        loop {
            if let SourceEvent::RunPhaseChanged { running: false, .. } =
                watch.events.recv().await.expect("watch channel open")
            {
                break;
            }
        }
    })
    .await
    .expect("interrupt idle transition timed out");

    // Journey 8: Creating a brand-new session in workspace-beta routes to the
    // second workspace, starts from an empty baseline, and streams cleanly.
    let created = conn
        .create_session(CreateRequest {
            request_id: "req_create_beta_1".into(),
            preferred_session: None,
            cwd: Some(harness.beta_dir.clone()),
            workspace: None,
            preset: None,
        })
        .await
        .expect("create session in workspace-beta");

    let updated_sessions = conn
        .list_sessions(None)
        .await
        .expect("list_sessions after create");
    let created_summary = updated_sessions
        .sessions
        .iter()
        .find(|s| s.native_id == created.native_id)
        .expect("newly created session appears in inventory");
    assert_eq!(
        created_summary.cwd.as_deref(),
        Some(harness.beta_dir.as_str())
    );

    let empty_history = conn
        .read_history(&created.native_id, None, 50)
        .await
        .expect("read empty history on new session");
    assert!(empty_history.messages.is_empty());

    let mut new_watch = conn
        .watch(
            &created.native_id,
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .expect("watch new session");

    let new_opening_cursor = timeout(Duration::from_secs(3), async {
        loop {
            if let SourceEvent::HistoryBatch { cursor, .. } =
                new_watch.events.recv().await.expect("new watch open")
            {
                break cursor;
            }
        }
    })
    .await
    .expect("new session opening HistoryBatch timed out");

    let first_send = conn
        .execute(NativeCommand::Send {
            request_id: "req_new_first_1".into(),
            session: created.native_id.clone(),
            input: TurnInput::Text("新建会话你好".into()),
        })
        .await
        .expect("send first message on new session");
    let first_receipt = match first_send {
        ExecutionOutcome::Confirmed(receipt) => receipt,
        other => panic!("expected Confirmed first send, got {other:?}"),
    };

    let mut new_streamed = String::new();
    let mut new_head_cursor: Option<HistoryCursor> = None;
    let mut new_settled = false;
    let mut new_idle = false;
    timeout(Duration::from_secs(5), async {
        while !(new_settled && new_idle) {
            match new_watch.events.recv().await.expect("new watch open") {
                SourceEvent::Live {
                    update: LiveUpdate::Delta { text, .. },
                    ..
                } => new_streamed.push_str(&text),
                SourceEvent::HistoryBatch {
                    messages, cursor, ..
                } => {
                    new_head_cursor = Some(cursor);
                    if messages
                        .iter()
                        .any(|m| message_text(m).contains("新会话已就绪"))
                    {
                        new_settled = true;
                    }
                }
                SourceEvent::RunPhaseChanged { running: false, .. } => {
                    new_idle = true;
                }
                SourceEvent::HistoryReset { reason, .. } => {
                    panic!("unexpected HistoryReset on new session: {reason}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("new session first turn timed out");

    assert_eq!(new_streamed, "新会话已就绪");
    let new_catchup = conn
        .read_history_at(
            &created.native_id,
            Some(new_opening_cursor),
            new_head_cursor,
            50,
        )
        .await
        .expect("incremental catch-up on new session from seq:0");
    let new_texts: Vec<String> = new_catchup.messages.iter().map(message_text).collect();
    assert_eq!(
        new_texts,
        vec!["新建会话你好".to_string(), "新会话已就绪".to_string()]
    );
    assert_eq!(
        first_receipt.message_id.as_deref(),
        Some(new_catchup.messages[0].message_id.as_str()),
        "new session first send receipt must equal committed user message_id"
    );

    // Journey 9: OpenCode v2 interactive form question surfaces to the phone
    // via question_batches, maps the selected label back to OpenCode's option
    // value, unblocks the turn, and clears the question inventory.
    assert!(
        conn.supports_question_batches(),
        "opencode adapter must advertise question batch support"
    );
    let q_send = conn
        .execute(NativeCommand::Send {
            request_id: "req_question_1".into(),
            session: session_id.clone(),
            input: TurnInput::Text("再来一个问题".into()),
        })
        .await
        .expect("send question-triggering prompt");
    assert!(q_send.is_confirmed());

    timeout(Duration::from_secs(5), async {
        loop {
            if let SourceEvent::QuestionsChanged { session } =
                watch.events.recv().await.expect("watch channel open")
            {
                if session == session_id {
                    break;
                }
            }
        }
    })
    .await
    .expect("QuestionsChanged timed out");

    let inv = conn
        .question_batches(&session_id)
        .await
        .expect("list question batches");
    assert_eq!(inv.batches.len(), 1);
    let batch = &inv.batches[0];
    assert!(batch.answerable);
    assert_eq!(batch.questions.len(), 1);
    assert_eq!(batch.questions[0].id, "capability");
    assert_eq!(batch.questions[0].options.len(), 2);

    let answer_outcome = conn
        .answer_question_batch(
            batch,
            &[BatchAnswerItem {
                id: "capability".into(),
                selected: vec!["In-app browser (Recommended)".into()],
                custom: None,
            }],
            None,
        )
        .await
        .expect("answer question batch");
    assert!(
        answer_outcome.is_confirmed(),
        "expected Confirmed question answer, got {answer_outcome:?}"
    );

    timeout(Duration::from_secs(5), async {
        loop {
            if let SourceEvent::HistoryBatch { messages, .. } =
                watch.events.recv().await.expect("watch channel open")
            {
                if messages
                    .iter()
                    .any(|m| message_text(m).contains("已选择：browser"))
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("post-question reply timed out");

    let inv_after = conn
        .question_batches(&session_id)
        .await
        .expect("list question batches after answer");
    assert!(inv_after.batches.is_empty());
}
