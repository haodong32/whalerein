//! Cross-process product-path contract tests.
//!
//! Every test here drives the real [`AcpAdapter`] against a real ACP child
//! process (`tests/fixtures/fake_acp_agent.rs`) over real newline-delimited
//! JSON-RPC on stdio. Nothing inside the adapter is mocked: the assertions are
//! the ones an owner's journey depends on — discovery, lazy start, streaming,
//! deterministic ids, approvals, busy protection, crash recovery and cleanup.
//!
//! Contract paths (§7.2 of `docs/architecture/acp-adapter.md`):
//!
//! 1. discovery and lazy start
//! 2. session creation with `cwd` passthrough
//! 3. send + streaming + no duplicate bubble
//! 4. incremental catch-up and backward paging
//! 5. `session/load` replay and `ensure_session_loaded`
//! 6. approval (approve)
//! 7. approval (reject) and non-`end_turn` stop reasons
//! 8. busy protection and interrupt
//! 9. model selection and the background activity stream
//! 10. subprocess crash and cleanup

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::mpsc;
use whalerein_hub::adapter::{AdapterError, CreateRequest};
use whalerein_hub::types::{
    ActivityEvent, Decision, ExecutionOutcome, HistoryBlock, HistoryCursor, HistoryMessage,
    Interests, LiveBlockKind, LiveUpdate, NativeCommand, NativeSessionId, NoticeCategory,
    RejectCode, SourceEvent, ToolOutcome, TurnInput,
};
use whalerein_hub::{AgentAdapter, AgentConnection, AttachedInstance, InstallState};
use whalerein_hub_acp::{AcpAdapter, AcpAgentEntry, AcpConfig};

/// Generous bound: the fixture answers in milliseconds, but a coverage build on
/// a loaded CI runner is slower than a plain `cargo test`.
const EVENT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the fixture waits for a permission reply. Tests that resolve an
/// approval act immediately; the one path that leaves a permission unanswered
/// only pays this short stall.
const PERMISSION_TIMEOUT_MS: &str = "3000";

struct Harness {
    dir: tempfile::TempDir,
    log: PathBuf,
    pid_file: PathBuf,
    adapter: AcpAdapter,
}

impl Harness {
    fn new(env: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let log = dir.path().join("agent.log");
        let pid_file = dir.path().join("agent.pid");
        let mut entry = AcpAgentEntry {
            id: "antigravity".into(),
            label: "Antigravity".into(),
            command: PathBuf::from(env!("CARGO_BIN_EXE_fake-acp-agent")),
            args: vec!["acp".into()],
            cwd: None,
            env: Default::default(),
            builtin: true,
        };
        entry
            .env
            .insert("FAKE_ACP_LOG".into(), log.display().to_string());
        entry
            .env
            .insert("FAKE_ACP_PID".into(), pid_file.display().to_string());
        for (key, value) in env {
            entry.env.insert((*key).into(), (*value).into());
        }
        entry.env.insert(
            "FAKE_ACP_PERMISSION_TIMEOUT_MS".into(),
            PERMISSION_TIMEOUT_MS.into(),
        );
        let adapter = AcpAdapter::new(AcpConfig {
            entries: vec![entry.clone()],
            cwd: Some(dir.path().to_path_buf()),
            request_timeout: Duration::from_secs(10),
            launch_timeout: Duration::from_secs(10),
            load_timeout: Duration::from_secs(10),
            prompt_timeout: Some(Duration::from_secs(10)),
            approval_ttl: Duration::from_secs(60),
            ..AcpConfig::default()
        });
        let _ = entry;
        Self {
            dir,
            log,
            pid_file,
            adapter,
        }
    }

    fn workdir(&self) -> PathBuf {
        let path = self.dir.path().join("workspace");
        std::fs::create_dir_all(&path).expect("workspace");
        path
    }

    fn log_entries(&self) -> Vec<Value> {
        let Ok(text) = std::fs::read_to_string(&self.log) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn log_methods(&self) -> Vec<String> {
        self.log_entries()
            .into_iter()
            .filter_map(|entry| {
                entry
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    fn log_calls(&self, method: &str) -> Vec<Value> {
        self.log_entries()
            .into_iter()
            .filter(|entry| entry.get("method").and_then(Value::as_str) == Some(method))
            .collect()
    }

    async fn attach(&self) -> AttachedInstance {
        let candidates = self.adapter.discover().await.expect("discover");
        assert_eq!(candidates.len(), 1, "exactly the configured agent");
        self.adapter
            .attach(&candidates[0])
            .await
            .expect("attach the fake ACP agent")
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn collect_until(
    events: &mut mpsc::Receiver<SourceEvent>,
    stop: impl Fn(&[SourceEvent]) -> bool,
) -> Vec<SourceEvent> {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        if stop(&collected) {
            return collected;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for the expected source events; saw {collected:?}"
        );
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(event)) => collected.push(event),
            Ok(None) => panic!("watch stream closed early; saw {collected:?}"),
            Err(_) => panic!("timed out waiting for the expected source events; saw {collected:?}"),
        }
    }
}

async fn collect_activity_until(
    events: &mut mpsc::Receiver<ActivityEvent>,
    stop: impl Fn(&[ActivityEvent]) -> bool,
) -> Vec<ActivityEvent> {
    let mut collected = Vec::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        if stop(&collected) {
            return collected;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for activity events; saw {collected:?}"
        );
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(event)) => collected.push(event),
            Ok(None) => panic!("activity stream closed early; saw {collected:?}"),
            Err(_) => panic!("timed out waiting for activity events; saw {collected:?}"),
        }
    }
}

fn history_messages(events: &[SourceEvent]) -> Vec<HistoryMessage> {
    events
        .iter()
        .filter_map(|event| match event {
            SourceEvent::HistoryBatch { messages, .. } => Some(messages.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn live_deltas(events: &[SourceEvent]) -> Vec<(NativeSessionId, LiveBlockKind, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            SourceEvent::Live {
                session,
                update: LiveUpdate::Delta { kind, text, .. },
                ..
            } => Some((session.clone(), *kind, text.clone())),
            _ => None,
        })
        .collect()
}

fn turn_finished(events: &[SourceEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, SourceEvent::RunPhaseChanged { running: false, .. }))
}

async fn open_watch(
    connection: &dyn AgentConnection,
    session: &NativeSessionId,
) -> (mpsc::Receiver<SourceEvent>, Option<HistoryCursor>) {
    let watch = connection
        .watch(
            session,
            Interests {
                conversation: true,
                questions: false,
                approvals: true,
            },
        )
        .await
        .expect("watch");
    (watch.events, watch.baseline)
}

async fn create_session(connection: &dyn AgentConnection, cwd: &Path) -> NativeSessionId {
    let created = connection
        .create_session(CreateRequest {
            request_id: "create-1".into(),
            preferred_session: None,
            cwd: Some(cwd.display().to_string()),
            workspace: None,
            preset: None,
        })
        .await
        .expect("session/new");
    created.native_id
}

async fn send(
    connection: &dyn AgentConnection,
    session: &NativeSessionId,
    text: &str,
) -> ExecutionOutcome {
    connection
        .execute(NativeCommand::Send {
            request_id: "req-1".into(),
            session: session.clone(),
            input: TurnInput::Text(text.to_string()),
        })
        .await
        .expect("send")
}

fn confirmed_receipt(outcome: ExecutionOutcome) -> whalerein_hub::types::Receipt {
    match outcome {
        ExecutionOutcome::Confirmed(receipt) => receipt,
        other => panic!("expected a confirmed receipt, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 1. Discovery and lazy start
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_1_discovery_is_read_only_and_attach_starts_the_agent() {
    let harness = Harness::new(&[]);
    let candidates = harness.adapter.discover().await.expect("discover");
    assert_eq!(candidates.len(), 1);
    let candidate = &candidates[0];
    assert_eq!(candidate.product, "acp");
    assert_eq!(candidate.label, "Antigravity");
    assert_eq!(candidate.profile, "Antigravity");
    assert_eq!(candidate.install, InstallState::Installed);
    assert!(!candidate.live, "discovery never starts the runtime");
    assert!(!candidate.agent_key.is_empty());
    assert!(!candidate.registration_key.is_empty());
    assert_eq!(candidate.endpoint.descriptor, "acp-stdio:antigravity");
    assert!(harness.adapter.can_start(candidate));
    assert!(
        harness.log_methods().is_empty(),
        "discovery must not spawn the agent"
    );

    let attached = harness.attach().await;
    assert_eq!(attached.identity.product_key, "acp");
    assert_eq!(attached.identity.label, "Antigravity");
    assert!(attached.identity.store == whalerein_hub::types::StoreKind::Isolated);
    assert!(attached.features.live_text);
    assert!(attached.features.live_reasoning);
    assert!(attached.features.tool_activity);
    assert!(attached.features.conversation_notices);
    assert!(!attached.features.attachments);
    assert!(attached.connection.probe_live().await);
    // The handshake happened exactly once.
    assert_eq!(harness.log_calls("initialize").len(), 1);

    // A device with no `agy` and no custom file has no ACP row at all.
    let empty = AcpAdapter::new(AcpConfig {
        entries: Vec::new(),
        probe: whalerein_hub_acp::AntigravityProbe {
            bin_override: Some(std::ffi::OsString::new()),
            ..Default::default()
        },
        ..AcpConfig::default()
    });
    assert!(empty.discover().await.expect("discover").is_empty());
}

// ---------------------------------------------------------------------------
// 2. Session creation with cwd passthrough
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_2_create_session_passes_cwd_and_appears_in_the_inventory() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let cwd = harness.workdir();

    let created = connection
        .create_session(CreateRequest {
            request_id: "create-1".into(),
            preferred_session: None,
            cwd: Some(cwd.display().to_string()),
            workspace: None,
            preset: None,
        })
        .await
        .expect("session/new");
    assert!(created.native_id.0.starts_with("sess-"));
    let calls = harness.log_calls("session/new");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["cwd"], cwd.display().to_string());

    let page = connection.list_sessions(None).await.expect("session/list");
    assert!(
        page.sessions
            .iter()
            .any(|session| session.native_id == created.native_id),
        "a created session must be listed"
    );
    let summary = page
        .sessions
        .iter()
        .find(|session| session.native_id == created.native_id)
        .expect("created summary");
    assert_eq!(summary.cwd.as_deref(), Some(cwd.to_str().unwrap()));
    assert!(summary.verified_target);

    // ACP has no workspace concept: a client workspace is refused, not dropped.
    let error = connection
        .create_session(CreateRequest {
            request_id: "create-2".into(),
            preferred_session: None,
            cwd: None,
            workspace: Some("/elsewhere".into()),
            preset: None,
        })
        .await
        .expect_err("a workspace must be refused");
    assert!(matches!(
        error,
        AdapterError::Rejected(RejectCode::Unsupported)
    ));
}

// ---------------------------------------------------------------------------
// 3. Send + streaming + no duplicate bubble
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_3_send_streams_text_reasoning_and_tools_without_a_duplicate_bubble() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let (mut events, baseline) = open_watch(connection, &session).await;
    assert_eq!(baseline.map(|cursor| cursor.0), Some("seq:0".to_string()));

    let receipt = confirmed_receipt(send(connection, &session, "hello there").await);
    let collected = collect_until(&mut events, turn_finished).await;

    // The committed user message is the receipt's message, exactly once.
    let messages = history_messages(&collected);
    let users: Vec<&HistoryMessage> = messages.iter().filter(|m| m.role == "user").collect();
    assert_eq!(users.len(), 1, "the user bubble must not be duplicated");
    assert_eq!(
        receipt.message_id.as_deref(),
        Some(users[0].message_id.as_str()),
        "Receipt.message_id must equal the committed user message id"
    );
    assert_eq!(users[0].text, "hello there");
    assert_eq!(users[0].delivery_id.as_deref(), Some("req-1"));
    assert_eq!(
        users[0].blocks,
        vec![HistoryBlock::Text {
            text: "hello there".into()
        }]
    );

    // Live text and reasoning both streamed.
    let deltas = live_deltas(&collected);
    assert!(deltas
        .iter()
        .any(|(_, kind, _)| *kind == LiveBlockKind::Text));
    assert!(deltas
        .iter()
        .any(|(_, kind, _)| *kind == LiveBlockKind::Reasoning));
    assert_eq!(
        deltas
            .iter()
            .filter(|(_, kind, _)| *kind == LiveBlockKind::Text)
            .map(|(_, _, text)| text.as_str())
            .collect::<String>(),
        "Hello from the fake agent."
    );

    // The assistant turn was sealed with an attempt-bearing message.
    let assistant = messages
        .iter()
        .find(|message| message.role == "assistant")
        .expect("committed assistant message");
    assert!(assistant.origin_attempt.is_some());
    assert!(assistant
        .blocks
        .iter()
        .any(|block| matches!(block, HistoryBlock::Reasoning { .. })));
    assert!(assistant
        .blocks
        .iter()
        .any(|block| matches!(block, HistoryBlock::Text { text } if text.contains("Hello"))));
    assert!(collected.iter().any(|event| matches!(
        event,
        SourceEvent::Live {
            update: LiveUpdate::Ended {
                committed: true,
                committed_seq: None
            },
            ..
        }
    )));
}

// ---------------------------------------------------------------------------
// 4. Incremental catch-up and backward paging
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_4_cursors_support_incremental_catch_up_and_backward_paging() {
    // This path deliberately leaves a permission unanswered: shorten the
    // fixture's wait so the turn ends promptly.
    let harness = Harness::new(&[("FAKE_ACP_PERMISSION_TIMEOUT_MS", "300")]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let (mut events, baseline) = open_watch(connection, &session).await;
    let baseline = baseline.expect("watch baseline");
    confirmed_receipt(send(connection, &session, "use a tool please").await);
    let collected = collect_until(&mut events, turn_finished).await;
    assert!(
        !collected
            .iter()
            .any(|event| matches!(event, SourceEvent::HistoryReset { .. })),
        "a real seq cursor must never force a history reset"
    );

    // Forward catch-up from the watch baseline.
    let page = connection
        .read_history_at(&session, Some(baseline.clone()), None, 100)
        .await
        .expect("incremental read");
    assert!(page.complete);
    assert!(page.next_cursor.is_none());
    assert!(page.messages.len() >= 3, "user + tool + assistant");
    assert_eq!(
        page.messages[0].role, "user",
        "a page is chronological, oldest first"
    );
    // The page head is the newest committed ordinal at the cut. It is not the
    // row count: a tool card revision consumes an ordinal without adding a new
    // row, which is exactly what keeps a watch cursor monotonic.
    let head = connection
        .read_history(&session, None, 100)
        .await
        .expect("head read")
        .head_cursor
        .expect("head cursor");
    assert_eq!(page.head_cursor.as_ref(), Some(&head));
    let head_seq = head.0.strip_prefix("seq:").unwrap().parse::<u64>().unwrap();
    assert!(head_seq >= page.messages.len() as u64);

    // Backward paging one message at a time must reconstruct the same history.
    let total = page.messages.len();
    let mut collected_backwards = Vec::new();
    let mut cursor: Option<HistoryCursor> = None;
    for _ in 0..total + 2 {
        let page = connection
            .read_history(&session, cursor.clone(), 1)
            .await
            .expect("paged read");
        assert_eq!(page.messages.len(), 1);
        collected_backwards.push(page.messages[0].clone());
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => {
                assert!(page.complete);
                break;
            }
        }
    }
    collected_backwards.reverse();
    let forward_ids: Vec<&str> = page
        .messages
        .iter()
        .map(|message| message.message_id.as_str())
        .collect();
    let backward_ids: Vec<&str> = collected_backwards
        .iter()
        .map(|message| message.message_id.as_str())
        .collect();
    assert_eq!(backward_ids, forward_ids, "no duplicates and no gaps");

    // Sentinels and an explicit cut behave as documented.
    let from_start = connection
        .read_history(&session, Some(HistoryCursor("history-start".into())), 1)
        .await
        .expect("forward from the oldest row");
    assert_eq!(from_start.messages.len(), 1);
    assert_eq!(from_start.messages[0].role, "user");
    let from_end = connection
        .read_history(&session, Some(HistoryCursor("history-end".into())), 1)
        .await
        .expect("backward from the newest row");
    assert_eq!(from_end.messages.len(), 1);
    let cut = HistoryCursor("seq:1".into());
    let cut_page = connection
        .read_history_at(&session, None, Some(cut), 100)
        .await
        .expect("cut read");
    assert_eq!(cut_page.messages.len(), 1);
    let head = connection
        .read_history(&session, None, 100)
        .await
        .expect("head read")
        .head_cursor
        .expect("head cursor");
    let beyond = connection
        .read_history_at(&session, Some(head.clone()), Some(head), 100)
        .await
        .expect("empty incremental read");
    assert!(beyond.messages.is_empty());
    assert!(beyond.complete);
    assert!(connection
        .read_history(&session, Some(HistoryCursor("bogus".into())), 10)
        .await
        .is_err());
}

// ---------------------------------------------------------------------------
// 5. session/load replay and ensure_session_loaded
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_5_an_unloaded_session_is_loaded_once_with_the_cached_cwd() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let inventory = connection.list_sessions(None).await.expect("session/list");
    let old = inventory
        .sessions
        .iter()
        .find(|session| session.native_id.0 == "sess-old")
        .expect("the fake agent seeds one unloaded session")
        .clone();
    assert_eq!(old.cwd.as_deref(), Some("/tmp/fake-acp-old"));

    // `read_state` on an unloaded session lazily triggers `session/load` once
    // and exposes both `selected_model` and structured `model_read`.
    let state = connection
        .read_state(&old.native_id)
        .await
        .expect("read_state triggers lazy load");
    assert_eq!(
        state.selected_model.as_deref(),
        Some("Antigravity/fake-pro")
    );
    assert_eq!(
        state
            .model_read
            .as_ref()
            .and_then(|r| r.pending.as_ref())
            .map(|c| c.model.as_str()),
        Some("fake-pro")
    );

    // `watch` reuses the already-loaded session without a second `session/load`.
    // Because `ensure_session_loaded` synchronizes with the FIFO dispatch
    // queue before returning, the full replay is already committed with no
    // sleep and no live/history event leakage.
    let (mut events, baseline) = open_watch(connection, &old.native_id).await;
    assert_eq!(baseline, Some(HistoryCursor("seq:3".into())));
    let loads = harness.log_calls("session/load");
    assert_eq!(loads.len(), 1, "the replay must run exactly once");
    assert_eq!(
        loads[0]["cwd"], "/tmp/fake-acp-old",
        "the cached cwd must be passed to session/load"
    );
    assert_eq!(loads[0]["sessionId"], "sess-old");

    // Replay is history, never a live attempt or live history batch.
    let mut replayed = Vec::new();
    while let Ok(event) = events.try_recv() {
        replayed.push(event);
    }
    assert!(
        !replayed.iter().any(|event| match event {
            SourceEvent::Live { .. } => true,
            SourceEvent::HistoryBatch { messages, .. } => !messages.is_empty(),
            _ => false,
        }),
        "a session load replay must not emit Live or non-empty HistoryBatch updates: {replayed:?}"
    );

    let first = connection
        .read_history(&old.native_id, None, 100)
        .await
        .expect("replayed history");
    assert_eq!(first.messages.len(), 3, "user + assistant + tool");
    assert_eq!(first.messages[0].role, "user");
    assert_eq!(first.messages[0].text, "Replayed question");
    assert_eq!(first.messages[1].role, "assistant");
    assert_eq!(first.messages[2].role, "tool");
    let first_ids: Vec<String> = first
        .messages
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    assert_eq!(first_ids[0], "acp-msg:sess-old:1");
    assert_eq!(
        harness.log_calls("session/load").len(),
        1,
        "later reads must reuse the loaded session"
    );

    // Write paths go through the same lazy load, and model switching works on a
    // replayed session too.
    let receipt = confirmed_receipt(
        connection
            .execute(NativeCommand::SetModel {
                session: old.native_id.clone(),
                model: "fake-pro".into(),
                effort: Some("High".into()),
            })
            .await
            .expect("set model"),
    );
    assert!(receipt.model_selection.is_some());
    assert_eq!(
        harness.log_calls("session/load").len(),
        1,
        "SetModel must not load twice"
    );
    // ACP v1 selects the model through a session configuration option; the
    // legacy `session/set_model` verb must not be used when the agent exposes
    // the canonical selector.
    assert!(
        harness.log_calls("session/set_model").is_empty(),
        "the canonical model selector must be used"
    );
    let calls = harness.log_calls("session/set_config_option");
    assert!(calls
        .iter()
        .any(|call| call["configId"] == "model" && call["value"] == "fake-pro"));
    assert!(calls
        .iter()
        .any(|call| call["configId"] == "thought_level" && call["value"] == "High"));

    // A second connection replays the same session into the same ids, so a
    // restart never renames a bubble.
    let second = harness.attach().await;
    let page = second
        .connection
        .read_history(&old.native_id, None, 100)
        .await
        .expect("replayed history on a new connection");
    let second_ids: Vec<String> = page
        .messages
        .iter()
        .map(|message| message.message_id.clone())
        .collect();
    assert_eq!(first_ids, second_ids);
}

// ---------------------------------------------------------------------------
// 6. Approval (approve)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_6_permission_approval_settles_the_tool_once() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let (mut events, _) = open_watch(connection, &session).await;

    confirmed_receipt(send(connection, &session, "please use a tool").await);
    let requested = collect_until(&mut events, |events| {
        events
            .iter()
            .any(|event| matches!(event, SourceEvent::ApprovalRequested(_)))
    })
    .await;
    let approval = requested
        .iter()
        .find_map(|event| match event {
            SourceEvent::ApprovalRequested(request) => Some(request.clone()),
            _ => None,
        })
        .expect("approval request");
    assert_eq!(approval.session, session);
    assert_eq!(approval.call_id, "call-1");
    assert_eq!(approval.tool_name, "Read notes.txt");
    assert!(!approval.native_guard.is_empty());

    let pending = connection
        .approvals(Some(&session))
        .await
        .expect("approvals");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].native_id, approval.native_id);

    let outcome = connection
        .resolve_approval(&approval, Decision::Approve)
        .await
        .expect("approve");
    assert!(outcome.is_confirmed());
    assert!(connection
        .approvals(Some(&session))
        .await
        .expect("approvals")
        .is_empty());
    // A second submission for the same request is a conflict, never a race.
    let conflict = connection
        .resolve_approval(&approval, Decision::Approve)
        .await
        .expect("second resolution");
    assert!(matches!(
        conflict,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));

    let collected = collect_until(&mut events, turn_finished).await;
    assert!(collected
        .iter()
        .any(|event| matches!(event, SourceEvent::ApprovalResolved { .. })));
    let tool = history_messages(&collected)
        .into_iter()
        .find(|message| message.role == "tool")
        .expect("tool card");
    let HistoryBlock::ToolActivity(activity) = &tool.blocks[0] else {
        panic!("tool card must carry tool activity");
    };
    assert_eq!(activity.outcome, ToolOutcome::Succeeded);
    assert_eq!(activity.call_id, "call-1");
    assert_eq!(
        harness.log_calls("session/request_permission.outcome")[0]["outcome"],
        "selected:allow-once"
    );
}

// ---------------------------------------------------------------------------
// 7. Approval (reject) and non-`end_turn` stop reasons
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_7_rejection_and_partial_stop_reasons_are_owner_visible() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let (mut events, _) = open_watch(connection, &session).await;

    confirmed_receipt(send(connection, &session, "please use a tool").await);
    let requested = collect_until(&mut events, |events| {
        events
            .iter()
            .any(|event| matches!(event, SourceEvent::ApprovalRequested(_)))
    })
    .await;
    let approval = requested
        .iter()
        .find_map(|event| match event {
            SourceEvent::ApprovalRequested(request) => Some(request.clone()),
            _ => None,
        })
        .expect("approval request");
    confirmed_receipt(
        connection
            .resolve_approval(&approval, Decision::Reject)
            .await
            .expect("reject"),
    );
    let collected = collect_until(&mut events, turn_finished).await;
    assert!(connection
        .approvals(None)
        .await
        .expect("approvals")
        .is_empty());
    let tool = history_messages(&collected)
        .into_iter()
        .find(|message| message.role == "tool")
        .expect("tool card");
    let HistoryBlock::ToolActivity(activity) = &tool.blocks[0] else {
        panic!("tool card must carry tool activity");
    };
    assert_eq!(activity.outcome, ToolOutcome::Failed);
    assert_eq!(
        harness.log_calls("session/request_permission.outcome")[0]["outcome"],
        "selected:reject-once"
    );

    // `max_tokens` is a committed turn with a readable notice.
    confirmed_receipt(send(connection, &session, "max output please").await);
    let collected = collect_until(&mut events, turn_finished).await;
    let notice = history_messages(&collected)
        .into_iter()
        .flat_map(|message| message.blocks)
        .find_map(|block| match block {
            HistoryBlock::Notice(notice) => Some(notice),
            _ => None,
        })
        .expect("a max_tokens notice");
    assert_eq!(notice.category, NoticeCategory::MaxOutput);
    assert!(notice.summary.is_some());

    // `refusal` is also committed, with its own notice.
    confirmed_receipt(send(connection, &session, "refusal please").await);
    let collected = collect_until(&mut events, turn_finished).await;
    assert!(collected.iter().any(|event| matches!(
        event,
        SourceEvent::Live {
            update: LiveUpdate::Ended {
                committed: true,
                ..
            },
            ..
        }
    )));
    let notice = history_messages(&collected)
        .into_iter()
        .flat_map(|message| message.blocks)
        .find_map(|block| match block {
            HistoryBlock::Notice(notice) => Some(notice),
            _ => None,
        })
        .expect("a refusal notice");
    assert_eq!(notice.category, NoticeCategory::Turn);
}

// ---------------------------------------------------------------------------
// 8. Busy protection and interrupt
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_8_a_running_turn_rejects_a_second_send_and_honours_interrupt() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let (mut events, _) = open_watch(connection, &session).await;
    let mut activity = connection.watch_activity().await.expect("activity");

    let receipt = confirmed_receipt(send(connection, &session, "slow please").await);
    let busy = send(connection, &session, "another message").await;
    assert!(
        matches!(
            busy,
            ExecutionOutcome::Rejected {
                code: RejectCode::Busy,
                ..
            }
        ),
        "a second send during a live turn must be rejected as Busy, got {busy:?}"
    );
    assert!(receipt.message_id.is_some());

    let interrupt = connection
        .execute(NativeCommand::Interrupt {
            session: session.clone(),
            turn: None,
        })
        .await
        .expect("interrupt");
    assert!(interrupt.is_confirmed());
    let collected = collect_until(&mut events, turn_finished).await;
    assert!(collected.iter().any(|event| matches!(
        event,
        SourceEvent::Live {
            update: LiveUpdate::Ended {
                committed: false,
                ..
            },
            ..
        }
    )));
    assert_eq!(harness.log_calls("session/cancel").len(), 1);
    let _ = collect_activity_until(&mut activity, |events| {
        events.iter().any(|event| {
            matches!(
                event,
                ActivityEvent::TurnEnded {
                    committed: false,
                    ..
                }
            )
        })
    })
    .await;

    // Interrupting an idle session is a definite, non-retryable conflict.
    let idle = connection
        .execute(NativeCommand::Interrupt {
            session: session.clone(),
            turn: None,
        })
        .await
        .expect("interrupt");
    assert!(matches!(
        idle,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// 9. Model selection and the background activity stream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn path_9_models_apply_and_the_activity_stream_reports_every_phase() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let (mut events, _) = open_watch(connection, &session).await;
    let mut activity = connection.watch_activity().await.expect("activity");

    let catalog = connection.models(&session).await.expect("models");
    let group = &catalog.groups[0];
    let ids: Vec<&str> = group.models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(ids, vec!["fake-default", "fake-pro"]);
    assert_eq!(
        group.models[0].efforts,
        vec!["Low".to_string(), "Medium".to_string(), "High".to_string()]
    );

    // Hub sends `SelectSessionModel` as `"{provider}/{model}"`. Verify the
    // adapter strips the profile prefix before calling the ACP agent and keeps
    // both `selected_model` and structured `model_read` accurate.
    let receipt = confirmed_receipt(
        connection
            .execute(NativeCommand::SetModel {
                session: session.clone(),
                model: "Antigravity/fake-pro".into(),
                effort: Some("Medium".into()),
            })
            .await
            .expect("set model"),
    );
    let selection = receipt.model_selection.expect("model selection receipt");
    assert_eq!(selection.provider, "Antigravity");
    assert_eq!(selection.model, "fake-pro");
    assert_eq!(selection.effort.as_deref(), Some("Medium"));
    assert!(
        harness.log_calls("session/set_model").is_empty(),
        "the canonical model selector must be used"
    );
    let calls = harness.log_calls("session/set_config_option");
    assert!(calls
        .iter()
        .any(|call| call["configId"] == "model" && call["value"] == "fake-pro"));
    assert!(calls
        .iter()
        .any(|call| call["configId"] == "thought_level" && call["value"] == "Medium"));
    let state = connection.read_state(&session).await.expect("state");
    assert_eq!(
        state.selected_model.as_deref(),
        Some("Antigravity/fake-pro")
    );
    assert_eq!(state.selected_effort.as_deref(), Some("Medium"));
    let pending = state
        .model_read
        .as_ref()
        .and_then(|read| read.pending.as_ref())
        .expect("structured model_read");
    assert_eq!(pending.provider, "Antigravity");
    assert_eq!(pending.model, "fake-pro");
    assert_eq!(pending.effort.as_deref(), Some("Medium"));

    // Agent-level `models("")` reuses the loaded session catalog without
    // sending an invalid `session/load { sessionId: "" }`.
    let agent_catalog = connection
        .models(&NativeSessionId(String::new()))
        .await
        .expect("agent-level models");
    assert_eq!(agent_catalog.groups[0].models.len(), 2);
    assert!(harness
        .log_calls("session/load")
        .iter()
        .all(|call| call["sessionId"] != ""));

    confirmed_receipt(send(connection, &session, "please use a tool").await);
    let requested = collect_until(&mut events, |events| {
        events
            .iter()
            .any(|event| matches!(event, SourceEvent::ApprovalRequested(_)))
    })
    .await;
    let approval = requested
        .iter()
        .find_map(|event| match event {
            SourceEvent::ApprovalRequested(request) => Some(request.clone()),
            _ => None,
        })
        .expect("approval request");
    confirmed_receipt(
        connection
            .resolve_approval(&approval, Decision::Approve)
            .await
            .expect("approve"),
    );
    let _ = collect_until(&mut events, turn_finished).await;

    let activity_events = collect_activity_until(&mut activity, |events| {
        events
            .iter()
            .any(|event| matches!(event, ActivityEvent::TurnEnded { .. }))
            && events
                .iter()
                .any(|event| matches!(event, ActivityEvent::AttentionChanged { .. }))
    })
    .await;
    assert!(activity_events
        .iter()
        .any(|event| matches!(event, ActivityEvent::RunPhaseChanged { running: true, .. })));
    assert!(activity_events
        .iter()
        .any(|event| matches!(event, ActivityEvent::AttentionChanged { .. })));
    assert!(activity_events.iter().any(|event| matches!(
        event,
        ActivityEvent::TurnEnded {
            committed: true,
            ..
        }
    )));
}

// ---------------------------------------------------------------------------
// 10. Subprocess crash and cleanup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_legacy_agent_without_a_model_selector_uses_session_set_model() {
    // Early ACP agents shipped `session/set_model` before the model became a
    // session configuration option. The adapter must still switch models there.
    let harness = Harness::new(&[("FAKE_ACP_LEGACY_SET_MODEL", "1")]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let catalog = connection.models(&session).await.expect("models");
    assert_eq!(
        catalog.groups[0]
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["fake-default", "fake-pro"]
    );
    let receipt = confirmed_receipt(
        connection
            .execute(NativeCommand::SetModel {
                session: session.clone(),
                model: "fake-pro".into(),
                effort: None,
            })
            .await
            .expect("set model"),
    );
    assert!(receipt.model_selection.is_some());
    assert_eq!(
        harness.log_calls("session/set_model")[0]["modelId"],
        "fake-pro"
    );
    assert!(harness
        .log_calls("session/set_config_option")
        .iter()
        .all(|call| call["configId"] != "model"));
}

#[tokio::test]
async fn path_10_a_crashed_agent_fails_fast_and_drop_reaps_the_child() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let (mut events, _) = open_watch(connection, &session).await;
    confirmed_receipt(send(connection, &session, "crash now").await);
    let collected = collect_until(&mut events, turn_finished).await;
    assert!(
        collected.iter().any(|event| matches!(
            event,
            SourceEvent::Live {
                update: LiveUpdate::Ended {
                    committed: false,
                    ..
                },
                ..
            }
        )),
        "a crashed turn must never leave the client in \"working…\""
    );

    // A dead transport fails fast instead of hanging on a request budget.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !connection.is_closed() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(connection.is_closed(), "the closed stream must be reported");
    assert!(!connection.probe_live().await);
    let started = std::time::Instant::now();
    let error = connection
        .list_sessions(None)
        .await
        .expect_err("closed source");
    assert!(started.elapsed() < Duration::from_secs(2), "must fail fast");
    assert!(matches!(error, AdapterError::Transport(_)));
    let error = connection
        .create_session(CreateRequest {
            request_id: "after-crash".into(),
            preferred_session: None,
            cwd: None,
            workspace: None,
            preset: None,
        })
        .await
        .expect_err("closed source");
    assert!(matches!(error, AdapterError::Transport(_)));
    let send_error = connection
        .execute(NativeCommand::Send {
            request_id: "send-after-crash".into(),
            session: session.clone(),
            input: TurnInput::Text("hello dead agent".into()),
        })
        .await
        .expect_err("send on closed source must fail fast");
    assert!(matches!(send_error, AdapterError::Transport(_)));
    drop(attached);

    // kill_on_drop: verify against a *live* child process that dropping the
    // last connection reference actually reaps it.
    let live_harness = Harness::new(&[]);
    let live_attached = live_harness.attach().await;
    let live_pid = wait_for_pid(&live_harness.pid_file).await;
    assert!(
        process_exists(live_pid),
        "live child must be running before drop"
    );
    drop(live_attached);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while process_exists(live_pid) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !process_exists(live_pid),
        "the live child must be reaped on drop"
    );
}

async fn wait_for_pid(path: &Path) -> u32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fixture never reported its pid"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn process_exists(_pid: u32) -> bool {
    false
}

// ---------------------------------------------------------------------------
// Additional product paths that share the same real subprocess
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_unauthenticated_agent_maps_to_unauthorized() {
    let harness = Harness::new(&[("FAKE_ACP_UNAUTHENTICATED", "1")]);
    let candidates = harness.adapter.discover().await.expect("discover");
    let error = match harness.adapter.attach(&candidates[0]).await {
        Ok(_) => panic!("a signed-out agent must not attach"),
        Err(error) => error,
    };
    assert!(matches!(error, AdapterError::Unauthorized), "got {error:?}");
}

#[tokio::test]
async fn an_agent_without_session_list_falls_back_to_the_local_inventory() {
    let harness = Harness::new(&[("FAKE_ACP_LIST_CAPABLE", "0")]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    let page = connection
        .list_sessions(None)
        .await
        .expect("local inventory");
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].native_id, session);
    assert!(harness.log_calls("session/list").is_empty());
}

#[tokio::test]
async fn an_agent_without_session_load_keeps_the_local_window() {
    let harness = Harness::new(&[("FAKE_ACP_LOAD_CAPABLE", "0")]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let inventory = connection.list_sessions(None).await.expect("session/list");
    let old = inventory
        .sessions
        .iter()
        .find(|session| session.native_id.0 == "sess-old")
        .expect("seeded session")
        .clone();
    let page = connection
        .read_history(&old.native_id, None, 100)
        .await
        .expect("local window");
    assert!(page.messages.is_empty());
    assert!(harness.log_calls("session/load").is_empty());
}

#[tokio::test]
async fn unsupported_commands_and_attachments_are_refused() {
    let harness = Harness::new(&[]);
    let attached = harness.attach().await;
    let connection = attached.connection.as_ref();
    let session = create_session(connection, &harness.workdir()).await;
    for command in [
        NativeCommand::Fork {
            session: session.clone(),
            from_turn: None,
        },
        NativeCommand::QueueList {
            session: session.clone(),
        },
        NativeCommand::AttachmentClose {
            handle: "handle".into(),
        },
    ] {
        assert!(matches!(
            connection.execute(command).await,
            Err(AdapterError::Unsupported)
        ));
    }
    assert!(matches!(
        connection
            .execute(NativeCommand::Send {
                request_id: "images".into(),
                session: session.clone(),
                input: TurnInput::WithImages {
                    text: "look".into(),
                    images: vec![whalerein_hub::types::InputImage {
                        media_type: "image/png".into(),
                        name: "x.png".into(),
                        data: vec![1, 2, 3],
                    }],
                },
            })
            .await,
        Ok(ExecutionOutcome::Rejected {
            code: RejectCode::Unsupported,
            ..
        })
    ));
    assert!(matches!(
        connection
            .execute(NativeCommand::Send {
                request_id: "empty".into(),
                session,
                input: TurnInput::Text("   ".into()),
            })
            .await,
        Ok(ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        })
    ));
}
