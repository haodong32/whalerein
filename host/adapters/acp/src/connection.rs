//! One live ACP agent: session inventory, turn state machine, streaming,
//! approvals and activity.
//!
//! The connection owns exactly one child process and one ACP stream. Sessions
//! are multiplexed by the agent over that stream; the Hub never spawns a
//! process per session.
//!
//! ## Turn contract
//!
//! `Send` reserves the turn, commits the user message, emits the committed
//! `HistoryBatch`, `Live::Started` and `RunPhaseChanged(true)`, returns a
//! `Confirmed` receipt whose `message_id` is exactly the committed user
//! message id, and only then spawns `session/prompt`. It never blocks on the
//! turn: the Hub's RPC budget is unrelated to how long an agent runs.
//!
//! When the prompt answers, the turn is sealed once: the assistant output and
//! any stop-reason notice are committed, `Live::Ended` and
//! `RunPhaseChanged(false)` are emitted, residual approvals are settled as
//! `cancelled`, and `TurnEnded` reaches the activity stream. A cancelled turn is
//! sealed with `committed: false` so the client never stays in "working…".

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, Mutex as AsyncMutex};

use whalerein_hub::adapter::{
    AdapterError, CreateRequest, CreatedSession, ModelCatalog, ModelGroup, ModelOption,
    SourceFeatures, WatchStream,
};
use whalerein_hub::types::{
    ActivityEvent, ApprovalRequest, CapabilitySet, Completeness, Decision, ExecutionOutcome,
    HistoryBlock, HistoryCursor, HistoryMessage, HistoryPage, InstanceIdentity, Interests,
    LiveBlockKind, LiveUpdate, ModelSelectionReceipt, NativeCommand, NativeSessionId, NativeTurnId,
    NoticeCategory, NoticeContent, NoticeState, OperationKind, Receipt, RejectCode, RuntimeState,
    ScopeProof, SessionSummary, SourceEvent, ToolActivity, ToolOutcome, ToolResultPart, ToolStage,
    TurnInput,
};

use crate::approval::ApprovalRegistry;
use crate::history::{self, HistoryStore};
use crate::protocol::{
    self, cancelled_permission_result, method, AgentCapabilities, AgentModel, ConfigOption,
    ContentBlock, InitializeResult, LoadSessionResult, NewSessionResult, PromptBlock, PromptResult,
    RequestPermissionParams, SessionListResult, SessionUpdate, SessionUpdateNotification,
    StopReason, ToolCallContent,
};
use crate::transport::{now_unix_ms, BoxedWork, Incoming, RpcClient, RpcFailure, StderrTail};

/// Most sessions one `session/list` page may return to the adapter.
const SESSION_PAGE_SIZE: usize = 200;

/// Bound applied to a tool summary read from a native tool call.
const TOOL_SUMMARY_BYTES: usize = 2048;

/// How long a watch keeps forwarding after its transport died.
///
/// A crashed agent closes the stream and fails the outstanding prompt almost
/// simultaneously. The turn's sealing events (`Live::Ended`, the failure
/// notice, `RunPhaseChanged(false)`) are published by that failure, so the
/// watch must outlive the stream by a moment or it would swallow the very
/// events that stop the client from showing "working…" forever.
const CLOSING_GRACE: Duration = Duration::from_secs(1);

/// Maximum time `Drop` waits to flush pending approval cancellations before
/// closing the transport and reaping the child process.
const DROP_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

/// Brief grace period after closing stdin so a child that just received a
/// permission cancellation can finish reading it before `kill_on_drop` sends
/// `SIGKILL`.
const DROP_CHILD_GRACE: Duration = Duration::from_millis(50);

/// One streaming block of the current turn.
struct TurnBlock {
    kind: LiveBlockKind,
    text: String,
}

struct SessionMeta {
    session_id: String,
    title: String,
    cwd: Option<String>,
    updated_at_unix_ms: i64,
    models: Vec<AgentModel>,
    config_options: Vec<ConfigOption>,
    selected_model: Option<String>,
    selected_effort: Option<String>,
    /// Session mode (`session/set_mode` / `current_mode_update`). A mode is not
    /// a model: ACP keeps them as separate selectors.
    selected_mode: Option<String>,
    running: bool,
    cancelling: bool,
    turn_seq: u64,
    turn: Option<String>,
    attempt: Option<String>,
    /// The agent has replayed this session on this connection (or created it),
    /// so its full history is in the local window.
    loaded: bool,
    /// A `session/load` replay is in progress; updates fold into history
    /// instead of the live stream.
    loading: bool,
    /// Created by this connection, so this runtime may mutate it.
    created_here: bool,
    load_lock: Arc<AsyncMutex<()>>,
    blocks: Vec<TurnBlock>,
    /// Monotonic block offset within the current turn so post-tool live deltas
    /// never reuse an earlier `block_id` after `flush_live_assistant`.
    block_offset: usize,
    /// Tool card state of the current turn, by native call id.
    tool_cards: HashMap<String, ToolActivity>,
    /// Accumulated text of the user message currently being replayed by
    /// `session/load`. Replay never streams.
    replay_user_text: Option<String>,
    /// Replayed assistant blocks of the message being accumulated.
    replay_blocks: Vec<HistoryBlock>,
}

impl SessionMeta {
    fn new(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            title: String::new(),
            cwd: None,
            updated_at_unix_ms: now_unix_ms(),
            models: Vec::new(),
            config_options: Vec::new(),
            selected_model: None,
            selected_effort: None,
            selected_mode: None,
            running: false,
            cancelling: false,
            turn_seq: 0,
            turn: None,
            attempt: None,
            loaded: false,
            loading: false,
            created_here: false,
            load_lock: Arc::new(AsyncMutex::new(())),
            blocks: Vec::new(),
            block_offset: 0,
            tool_cards: HashMap::new(),
            replay_user_text: None,
            replay_blocks: Vec::new(),
        }
    }

    fn push_block(&mut self, kind: LiveBlockKind, text: &str) -> usize {
        match self.blocks.last_mut() {
            Some(block) if block.kind == kind => {
                block.text.push_str(text);
                self.blocks.len() - 1
            }
            _ => {
                self.blocks.push(TurnBlock {
                    kind,
                    text: text.to_string(),
                });
                self.blocks.len() - 1
            }
        }
    }

    fn block_id(&self, attempt: &str, index: usize) -> String {
        format!("acp-block:{attempt}:{}", self.block_offset + index)
    }

    fn reset_turn(&mut self) {
        self.running = false;
        self.cancelling = false;
        self.turn = None;
        self.attempt = None;
        self.blocks.clear();
        self.block_offset = 0;
        self.tool_cards.clear();
    }
}

struct State {
    /// The connection's own dispatch queue. A prompt settlement is posted here
    /// so it runs after every frame the reader already forwarded.
    incoming: mpsc::UnboundedSender<Incoming>,
    sessions: AsyncMutex<HashMap<String, SessionMeta>>,
    history: HistoryStore,
    approvals: ApprovalRegistry,
    events: broadcast::Sender<SourceEvent>,
    activity: broadcast::Sender<ActivityEvent>,
    capabilities: AgentCapabilities,
    profile: String,
    profile_label: String,
    default_cwd: Option<PathBuf>,
    approval_ttl: Duration,
    prompt_timeout: Option<Duration>,
    load_timeout: Duration,
    stderr: StderrTail,
}

pub(crate) struct ConnectionConfig {
    pub profile: String,
    pub profile_label: String,
    pub default_cwd: Option<PathBuf>,
    pub approval_ttl: Duration,
    pub load_timeout: Duration,
    pub prompt_timeout: Option<Duration>,
}

pub(crate) struct AcpConnection {
    identity: InstanceIdentity,
    capabilities: CapabilitySet,
    rpc: Arc<RpcClient>,
    state: Arc<State>,
    child: std::sync::Mutex<Option<tokio::process::Child>>,
    closing: AtomicBool,
}

async fn shutdown_parts(state: &State, rpc: &RpcClient, child: Option<tokio::process::Child>) {
    let pending = state.approvals.drain_all();
    let flushed_any = !pending.is_empty();
    if flushed_any {
        let _ = tokio::time::timeout(DROP_FLUSH_TIMEOUT, async {
            for resolution in pending {
                let _ = rpc
                    .respond(&resolution.upstream_id, resolution.outcome.to_wire())
                    .await;
            }
        })
        .await;
    }
    rpc.close();
    let _ = tokio::time::timeout(DROP_CHILD_GRACE, rpc.close_writer()).await;
    if let Some(mut child) = child {
        let grace = if flushed_any {
            DROP_FLUSH_TIMEOUT
        } else {
            DROP_CHILD_GRACE
        };
        let _ = tokio::time::timeout(grace, child.wait()).await;
        drop(child);
    }
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        if self.closing.swap(true, Ordering::AcqRel) {
            return;
        }
        // Safety net for unawaited drops: move the child handle into a
        // shutdown task so `kill_on_drop` does not send `SIGKILL` before
        // pending `session/request_permission` cancellations are flushed.
        self.rpc.fail_pending();
        let state = Arc::clone(&self.state);
        let rpc = Arc::clone(&self.rpc);
        let child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                shutdown_parts(&state, &rpc, child).await;
            });
        } else {
            state.approvals.clear();
            rpc.close();
            drop(child);
        }
    }
}

impl AcpConnection {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        identity: InstanceIdentity,
        capabilities: CapabilitySet,
        init: InitializeResult,
        rpc: Arc<RpcClient>,
        incoming_tx: mpsc::UnboundedSender<Incoming>,
        mut incoming: mpsc::UnboundedReceiver<Incoming>,
        child: Option<tokio::process::Child>,
        stderr: StderrTail,
        config: ConnectionConfig,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(512);
        let (activity, _) = broadcast::channel(256);
        let state = Arc::new(State {
            incoming: incoming_tx,
            sessions: AsyncMutex::new(HashMap::new()),
            history: HistoryStore::new(),
            approvals: ApprovalRegistry::new(),
            events,
            activity,
            capabilities: init.agent_capabilities,
            profile: config.profile,
            profile_label: config.profile_label,
            default_cwd: config.default_cwd,
            approval_ttl: config.approval_ttl,
            prompt_timeout: config.prompt_timeout,
            load_timeout: config.load_timeout,
            stderr,
        });
        let connection = Arc::new(Self {
            identity,
            capabilities,
            rpc,
            state,
            child: std::sync::Mutex::new(child),
            closing: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&connection);
        let dispatcher = tokio::spawn(async move {
            while let Some(frame) = incoming.recv().await {
                let Some(connection) = weak.upgrade() else {
                    break;
                };
                connection.dispatch(frame).await;
            }
        });
        // The dispatcher only holds a weak reference, so it ends with the
        // connection. Keep the handle detached instead of joining on drop.
        drop(dispatcher);
        connection
    }

    fn publish(&self, event: SourceEvent) {
        let _ = self.state.events.send(event);
    }

    fn publish_activity(&self, event: ActivityEvent) {
        let _ = self.state.activity.send(event);
    }

    async fn dispatch(&self, frame: Incoming) {
        match frame {
            Incoming::Work(work) => {
                // Runs after every frame the reader forwarded ahead of it.
                work.await;
            }
            Incoming::Notification { method, params } => {
                if method == method::SESSION_UPDATE {
                    self.on_session_update(params).await;
                }
            }
            Incoming::Request { id, method, params } => {
                if method == method::SESSION_REQUEST_PERMISSION {
                    self.on_permission_request(id, params).await;
                } else {
                    // The Hub is not a filesystem or terminal client. A method
                    // it never advertised is refused explicitly.
                    let _ = self
                        .rpc
                        .respond_error(&id, protocol::METHOD_NOT_FOUND, "unsupported client method")
                        .await;
                }
            }
        }
    }

    async fn ensure_meta(&self, session_id: &str) {
        let mut sessions = self.state.sessions.lock().await;
        sessions
            .entry(session_id.to_string())
            .or_insert_with(|| SessionMeta::new(session_id));
    }

    fn summarize(&self, meta: &SessionMeta) -> SessionSummary {
        SessionSummary {
            native_id: NativeSessionId(meta.session_id.clone()),
            title: if meta.title.trim().is_empty() {
                "New session".to_string()
            } else {
                meta.title.clone()
            },
            cwd: meta.cwd.clone(),
            updated_at_unix_ms: meta.updated_at_unix_ms,
            scope: ScopeProof {
                store_id: Some(self.state.profile.clone()),
                proved_membership: true,
                evidence: "ACP agent session on this connection".to_string(),
            },
            // Any listed session can be loaded and then prompted on this
            // connection, so this runtime can prove a mutation target even
            // before the first replay. Without `loadSession` only a session
            // created here is a proven target.
            verified_target: meta.loaded
                || meta.created_here
                || self.state.capabilities.load_session,
            running: meta.running,
            queued_prompts: 0,
            archived: false,
            needs_confirmation: !self
                .state
                .approvals
                .snapshot(Some(&NativeSessionId(meta.session_id.clone())))
                .is_empty(),
        }
    }

    async fn publish_summary(&self, session_id: &str) {
        let sessions = self.state.sessions.lock().await;
        if let Some(meta) = sessions.get(session_id) {
            let summary = self.summarize(meta);
            drop(sessions);
            self.publish(SourceEvent::SessionUpserted(summary));
        }
    }

    // -----------------------------------------------------------------------
    // session/update handling
    // -----------------------------------------------------------------------

    async fn on_session_update(&self, params: Value) {
        let Ok(notification) = serde_json::from_value::<SessionUpdateNotification>(params) else {
            // A malformed update is dropped: one bad frame must never tear down
            // a live watch for every session.
            return;
        };
        let Some(session_id) = notification.session_id else {
            return;
        };
        self.ensure_meta(&session_id).await;
        match notification.update {
            SessionUpdate::UserMessageChunk { content } => {
                self.fold_replay_user(&session_id, &content).await;
            }
            SessionUpdate::AgentMessageChunk { content } => {
                self.stream_chunk(&session_id, LiveBlockKind::Text, &content)
                    .await;
            }
            SessionUpdate::AgentThoughtChunk { content } => {
                self.stream_chunk(&session_id, LiveBlockKind::Reasoning, &content)
                    .await;
            }
            SessionUpdate::ToolCall {
                tool_call_id,
                title,
                kind,
                status,
                content,
                raw_input,
                locations,
            } => {
                let Some(call_id) = tool_call_id else { return };
                let activity = tool_activity(
                    &call_id,
                    title.as_deref(),
                    kind.as_deref(),
                    status.as_deref(),
                    &content,
                    raw_input.as_ref(),
                    &locations,
                );
                self.commit_tool(&session_id, &call_id, activity).await;
            }
            SessionUpdate::ToolCallUpdate {
                tool_call_id,
                title,
                kind,
                status,
                content,
                raw_input,
            } => {
                let Some(call_id) = tool_call_id else { return };
                self.update_tool(
                    &session_id,
                    &call_id,
                    title.as_deref(),
                    kind.as_deref(),
                    status.as_deref(),
                    &content,
                    raw_input.as_ref(),
                )
                .await;
            }
            SessionUpdate::SessionInfoUpdate { title, updated_at } => {
                {
                    let mut sessions = self.state.sessions.lock().await;
                    if let Some(meta) = sessions.get_mut(&session_id) {
                        if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                            meta.title = history::clamp_text(title);
                        }
                        if let Some(updated_at) = updated_at {
                            meta.updated_at_unix_ms = if updated_at < 10_000_000_000 {
                                updated_at.saturating_mul(1000)
                            } else {
                                updated_at
                            };
                        } else {
                            meta.updated_at_unix_ms = meta.updated_at_unix_ms.max(now_unix_ms());
                        }
                    }
                }
                self.publish_summary(&session_id).await;
            }
            SessionUpdate::CurrentModeUpdate { mode_id } => {
                {
                    let mut sessions = self.state.sessions.lock().await;
                    if let Some(meta) = sessions.get_mut(&session_id) {
                        if let Some(mode_id) = mode_id {
                            meta.selected_mode = Some(mode_id);
                        }
                    }
                }
                self.publish_summary(&session_id).await;
            }
            SessionUpdate::ConfigOptionUpdate {
                config_id,
                value,
                config_options,
            } => {
                {
                    let mut sessions = self.state.sessions.lock().await;
                    if let Some(meta) = sessions.get_mut(&session_id) {
                        if !config_options.is_empty() {
                            meta.config_options = config_options;
                            sync_selectors_from_config(meta);
                        }
                        if let (Some(config_id), Some(value)) = (config_id, value) {
                            apply_config_option(meta, &config_id, &value);
                        }
                    }
                }
                self.publish_summary(&session_id).await;
            }
            // Unknown and informational updates (plans, command catalogs) are
            // acknowledged and ignored: ACP is extensible and a new variant must
            // never break the stream.
            SessionUpdate::Unknown => {}
        }
    }

    async fn stream_chunk(&self, session_id: &str, kind: LiveBlockKind, content: &ContentBlock) {
        let Some(text) = content.text() else {
            return;
        };
        let text = text.to_string();
        let (attempt, block_id) = {
            let mut sessions = self.state.sessions.lock().await;
            let Some(meta) = sessions.get_mut(session_id) else {
                return;
            };
            if meta.loading {
                // `session/load` replays history; its chunks are history, never
                // a live attempt.
                flush_replay_user(meta, session_id, &self.state.history);
                push_replay_block(meta, kind, &text);
                return;
            }
            let Some(attempt) = meta.attempt.clone() else {
                // Output without a reserved turn: keep the text in history so
                // nothing is lost, but never invent a live attempt.
                meta.push_block(kind, &text);
                return;
            };
            let index = meta.push_block(kind, &text);
            let block_id = meta.block_id(&attempt, index);
            (attempt, block_id)
        };
        self.publish(SourceEvent::Live {
            session: NativeSessionId(session_id.to_string()),
            attempt,
            update: LiveUpdate::Delta {
                block_id,
                kind,
                text,
            },
        });
    }

    /// Fold a replayed `user_message_chunk` into history.
    async fn fold_replay_user(&self, session_id: &str, content: &ContentBlock) {
        let Some(text) = content.text() else { return };
        let mut sessions = self.state.sessions.lock().await;
        let Some(meta) = sessions.get_mut(session_id) else {
            return;
        };
        if !meta.loading {
            // In a live turn the user message is already committed by `Send`;
            // an echoed chunk would duplicate the bubble.
            return;
        }
        // A user chunk starts a new message: seal the assistant output first.
        flush_replay_assistant(meta, session_id, &self.state.history);
        let buffer = meta.replay_user_text.take().unwrap_or_default() + text;
        meta.replay_user_text = Some(history::clamp_text(buffer));
    }

    async fn flush_replay(&self, session_id: &str) {
        let mut sessions = self.state.sessions.lock().await;
        if let Some(meta) = sessions.get_mut(session_id) {
            flush_replay_user(meta, session_id, &self.state.history);
            flush_replay_assistant(meta, session_id, &self.state.history);
        }
    }

    async fn commit_tool(&self, session_id: &str, call_id: &str, activity: ToolActivity) {
        let (publish, flushed_row) = {
            let mut sessions = self.state.sessions.lock().await;
            if let Some(meta) = sessions.get_mut(session_id) {
                let loading = meta.loading;
                let flushed_row = if loading {
                    // Keep replayed history in order: the user and assistant
                    // messages already seen precede this tool card.
                    flush_replay_user(meta, session_id, &self.state.history);
                    flush_replay_assistant(meta, session_id, &self.state.history);
                    None
                } else {
                    // Seal any pre-tool assistant blocks so live ordering and
                    // deterministic ordinals match `session/load` replay.
                    flush_live_assistant(meta, session_id, &self.state.history)
                };
                meta.tool_cards
                    .insert(call_id.to_string(), activity.clone());
                (!loading, flushed_row)
            } else {
                (true, None)
            }
        };
        if let Some(row) = flushed_row {
            self.publish(SourceEvent::HistoryBatch {
                session: NativeSessionId(session_id.to_string()),
                from: None,
                messages: vec![row.message],
                cursor: row.cursor,
            });
        }
        self.publish_tool(session_id, call_id, activity, publish);
    }

    #[allow(clippy::too_many_arguments)]
    async fn update_tool(
        &self,
        session_id: &str,
        call_id: &str,
        title: Option<&str>,
        kind: Option<&str>,
        status: Option<&str>,
        content: &[ToolCallContent],
        raw_input: Option<&Value>,
    ) {
        let (activity, publish, flushed_row) = {
            let mut sessions = self.state.sessions.lock().await;
            let Some(meta) = sessions.get_mut(session_id) else {
                return;
            };
            let loading = meta.loading;
            let flushed_row = if loading {
                flush_replay_user(meta, session_id, &self.state.history);
                flush_replay_assistant(meta, session_id, &self.state.history);
                None
            } else {
                flush_live_assistant(meta, session_id, &self.state.history)
            };
            let mut activity =
                meta.tool_cards
                    .get(call_id)
                    .cloned()
                    .unwrap_or_else(|| ToolActivity {
                        call_id: call_id.to_string(),
                        name: title
                            .or(kind)
                            .map(str::to_string)
                            .unwrap_or_else(|| "tool".into()),
                        summary: None,
                        progress: None,
                        stages: vec![ToolStage::Preparation, ToolStage::Execution],
                        result: Vec::new(),
                        outcome: ToolOutcome::Unspecified,
                        failure_code: None,
                        questions: Vec::new(),
                    });
            if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                activity.name = history::clamp_text(title.to_string());
            }
            if let Some(status) = status {
                activity.outcome = tool_outcome(status);
            }
            for part in content {
                if let Some(summary) = part.summary() {
                    push_result(&mut activity, summary);
                }
            }
            if activity.summary.is_none() {
                if let Some(summary) = raw_input.and_then(raw_input_summary) {
                    activity.summary = Some(summary);
                }
            }
            meta.tool_cards
                .insert(call_id.to_string(), activity.clone());
            (activity, !loading, flushed_row)
        };
        if let Some(row) = flushed_row {
            self.publish(SourceEvent::HistoryBatch {
                session: NativeSessionId(session_id.to_string()),
                from: None,
                messages: vec![row.message],
                cursor: row.cursor,
            });
        }
        self.publish_tool(session_id, call_id, activity, publish);
    }

    fn publish_tool(&self, session_id: &str, call_id: &str, activity: ToolActivity, publish: bool) {
        let message = HistoryMessage {
            message_id: history::tool_message_id(session_id, call_id),
            origin_attempt: None,
            delivery_id: None,
            role: "tool".into(),
            authored_at_unix_ms: now_unix_ms(),
            text: activity.summary.clone().unwrap_or_default(),
            blocks: vec![HistoryBlock::ToolActivity(activity)],
        };
        let row = self.state.history.append_revision(
            session_id,
            &history::tool_message_id(session_id, call_id),
            message,
        );
        if publish {
            self.publish(SourceEvent::HistoryBatch {
                session: NativeSessionId(session_id.to_string()),
                from: None,
                messages: vec![row.message],
                cursor: row.cursor,
            });
        }
    }

    async fn on_permission_request(&self, id: Value, params: Value) {
        let params: RequestPermissionParams = protocol::decode_object(params);
        let Some(session_id) = params.session_id else {
            let _ = self.rpc.respond(&id, cancelled_permission_result()).await;
            return;
        };
        let tool_call = params.tool_call.unwrap_or_default();
        let call_id = tool_call
            .tool_call_id
            .filter(|call_id| !call_id.is_empty())
            .unwrap_or_else(|| format!("unknown-{}", now_unix_ms()));
        let title = tool_call
            .title
            .filter(|title| !title.trim().is_empty())
            .or(tool_call.kind)
            .unwrap_or_else(|| "tool".into());
        // A permission names a session this connection must know about, even
        // when no watch or inventory page has seen it yet.
        self.ensure_meta(&session_id).await;
        let (turn, loading) = {
            let sessions = self.state.sessions.lock().await;
            sessions
                .get(&session_id)
                .map(|meta| (meta.turn.clone(), meta.loading))
                .unwrap_or((None, false))
        };
        if loading {
            // A replayed turn is history. Asking the owner to approve a tool
            // that already ran would be a lie, so the request is declined.
            let _ = self.rpc.respond(&id, cancelled_permission_result()).await;
            return;
        }
        let request = self.state.approvals.register(
            &session_id,
            turn.as_deref(),
            &title,
            &call_id,
            &format!("Allow {title} to run?"),
            params.options,
            id,
            self.state.approval_ttl,
        );
        self.publish(SourceEvent::ApprovalRequested(request.clone()));
        self.publish_activity(ActivityEvent::AttentionChanged {
            session: NativeSessionId(session_id),
        });
    }

    // -----------------------------------------------------------------------
    // Lazy loading
    // -----------------------------------------------------------------------

    /// Load (or replay) a session before any operation that reads or writes it.
    ///
    /// The `load` runs at most once per session per connection, under a
    /// per-session lock, with the cached `cwd` the agent itself reported. A
    /// session created on this connection is already loaded unless its window
    /// was evicted from the bounded history cache.
    async fn ensure_session_loaded(&self, session_id: &str) -> Result<(), AdapterError> {
        if session_id.is_empty() {
            return Err(AdapterError::Rejected(RejectCode::NotFound));
        }
        let (load_lock, provisional) = {
            let mut sessions = self.state.sessions.lock().await;
            if let Some(meta) = sessions.get_mut(session_id) {
                if meta.loaded
                    && (!self.state.capabilities.load_session
                        || self.state.history.has_session(session_id))
                {
                    return Ok(());
                }
                if meta.loaded && !self.state.history.has_session(session_id) {
                    meta.loaded = false;
                }
                (meta.load_lock.clone(), false)
            } else {
                if !self.state.capabilities.load_session {
                    // Without `loadSession`, never insert a phantom entry into
                    // `state.sessions`; callers that require an existing
                    // session (`read_history`, `read_state`, `send`) check
                    // membership explicitly.
                    return Ok(());
                }
                let meta = SessionMeta::new(session_id);
                let lock = meta.load_lock.clone();
                sessions.insert(session_id.to_string(), meta);
                (lock, true)
            }
        };
        if !self.state.capabilities.load_session {
            // The agent cannot replay a persisted session. The local window is
            // the only truth this connection has, and it is already complete.
            let mut sessions = self.state.sessions.lock().await;
            if let Some(meta) = sessions.get_mut(session_id) {
                meta.loaded = true;
            }
            self.state.history.touch_session(session_id);
            return Ok(());
        }
        let _guard = load_lock.lock().await;
        let cwd = {
            let mut sessions = self.state.sessions.lock().await;
            let meta = sessions
                .get_mut(session_id)
                .ok_or(AdapterError::Rejected(RejectCode::NotFound))?;
            if meta.loaded && self.state.history.has_session(session_id) {
                return Ok(());
            }
            meta.loaded = false;
            meta.loading = true;
            meta.blocks.clear();
            meta.block_offset = 0;
            meta.tool_cards.clear();
            meta.replay_user_text = None;
            meta.replay_blocks.clear();
            meta.cwd
                .clone()
                .or_else(|| {
                    self.state
                        .default_cwd
                        .as_ref()
                        .map(|cwd| cwd.display().to_string())
                })
                .or_else(home_dir)
        };
        self.state.history.clear_session(session_id);
        let mut cancel_guard = LoadCancelGuard {
            state: Arc::clone(&self.state),
            session_id: session_id.to_string(),
            provisional,
            armed: true,
        };
        let Some(cwd) = cwd else {
            cancel_guard.armed = false;
            self.clear_loading(session_id, provisional).await;
            return Err(AdapterError::AttachmentRejected(
                "no working directory is available to load this ACP session".into(),
            ));
        };
        let params = protocol::load_session_params(session_id, &cwd);
        let reply = self
            .rpc
            .request_with_timeout(method::SESSION_LOAD, params, Some(self.state.load_timeout))
            .await;
        match reply {
            Ok(Ok(value)) => {
                // Synchronize with the FIFO dispatch loop so every replayed
                // `session/update` that arrived before the `session/load`
                // response is folded into history before we seal the replay.
                let (barrier_tx, barrier_rx) = tokio::sync::oneshot::channel();
                let _ = self
                    .state
                    .incoming
                    .send(Incoming::Work(Box::pin(async move {
                        let _ = barrier_tx.send(());
                    })));
                let _ = barrier_rx.await;

                let result: LoadSessionResult = protocol::decode_object(value);
                self.flush_replay(session_id).await;
                self.state.history.touch_session(session_id);
                let mut sessions = self.state.sessions.lock().await;
                if let Some(meta) = sessions.get_mut(session_id) {
                    apply_load_result(meta, &result);
                    meta.loading = false;
                    meta.loaded = true;
                    meta.tool_cards.clear();
                }
                cancel_guard.armed = false;
                Ok(())
            }
            Ok(Err(error)) => {
                cancel_guard.armed = false;
                if protocol::is_authentication_error(
                    error.code,
                    &error.message,
                    error.data.as_ref(),
                ) {
                    self.clear_loading(session_id, provisional).await;
                    return Err(AdapterError::Unauthorized);
                }
                if error.code == protocol::METHOD_NOT_FOUND {
                    if provisional {
                        self.clear_loading(session_id, true).await;
                        return Err(AdapterError::Rejected(RejectCode::NotFound));
                    }
                    // `session/load` is not implemented after all: fall back to
                    // the local window for a known session instead of failing
                    // every later read.
                    self.clear_loading(session_id, false).await;
                    let mut sessions = self.state.sessions.lock().await;
                    if let Some(meta) = sessions.get_mut(session_id) {
                        meta.loaded = true;
                    }
                    self.state.history.touch_session(session_id);
                    return Ok(());
                }
                self.clear_loading(session_id, provisional).await;
                Err(AdapterError::Protocol(error.message))
            }
            Err(failure) => {
                cancel_guard.armed = false;
                self.clear_loading(session_id, provisional).await;
                Err(failure_with_tail(&failure, &self.state.stderr))
            }
        }
    }

    async fn clear_loading(&self, session_id: &str, remove_if_provisional: bool) {
        {
            let mut sessions = self.state.sessions.lock().await;
            clear_loading_locked(&mut sessions, session_id, remove_if_provisional);
        }
        self.state.history.clear_session(session_id);
    }

    // -----------------------------------------------------------------------
    // Commands
    // -----------------------------------------------------------------------

    async fn send(
        &self,
        request_id: &str,
        session: &NativeSessionId,
        input: &TurnInput,
    ) -> Result<ExecutionOutcome, AdapterError> {
        if whalerein_hub::AgentConnection::is_closed(self) {
            return Err(AdapterError::Transport(
                "the ACP agent connection is closed".into(),
            ));
        }
        let text = match turn_input_text(input) {
            Ok(text) => text,
            Err(AdapterError::Rejected(code)) => {
                return Ok(ExecutionOutcome::Rejected {
                    code,
                    detail: "this ACP agent does not accept inline images".into(),
                })
            }
            Err(error) => return Err(error),
        };
        if text.trim().is_empty() {
            return Ok(ExecutionOutcome::Rejected {
                code: RejectCode::InvalidRequest,
                detail: "an empty prompt cannot be sent".into(),
            });
        }
        let session_id = session.0.clone();
        self.ensure_session_loaded(&session_id).await?;
        let attempt = format!("acp-turn:{session_id}:{request_id}");
        let turn_seq = {
            let mut sessions = self.state.sessions.lock().await;
            let meta = sessions
                .get_mut(&session_id)
                .ok_or(AdapterError::Rejected(RejectCode::NotFound))?;
            if meta.running {
                return Ok(ExecutionOutcome::Rejected {
                    code: RejectCode::Busy,
                    detail: "an agent turn is already running on this session".into(),
                });
            }
            meta.running = true;
            meta.cancelling = false;
            meta.turn_seq = meta.turn_seq.wrapping_add(1);
            meta.blocks.clear();
            meta.block_offset = 0;
            meta.tool_cards.clear();
            meta.turn = Some(attempt.clone());
            meta.attempt = Some(attempt.clone());
            meta.updated_at_unix_ms = now_unix_ms();
            meta.turn_seq
        };
        let mut cancel_guard = SendCancelGuard {
            state: Arc::clone(&self.state),
            session_id: session_id.clone(),
            attempt: attempt.clone(),
            turn_seq,
            armed: true,
        };

        // Hold the FIFO dispatch loop behind a short gate while `run_prompt`
        // flushes the `session/prompt` frame and `send()` commits the user row
        // + `Live::Started`. This guarantees fast `session/update` chunks and
        // tool calls never overtake the user prompt, while dropping `gate_tx`
        // on failure or cancellation immediately unblocks the loop.
        let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
        let _ = self
            .state
            .incoming
            .send(Incoming::Work(Box::pin(async move {
                let _ = gate_rx.await;
            })));

        let (write_ack_tx, write_ack_rx) = tokio::sync::oneshot::channel();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let state = Arc::clone(&self.state);
        let rpc = Arc::clone(&self.rpc);
        let session_for_task = session_id.clone();
        let attempt_for_task = attempt.clone();
        let text_for_task = text.clone();
        tokio::spawn(async move {
            run_prompt(
                state,
                rpc,
                session_for_task,
                attempt_for_task,
                turn_seq,
                text_for_task,
                write_ack_tx,
                ready_rx,
            )
            .await;
        });

        match write_ack_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(failure)) => {
                drop(gate_tx);
                {
                    let mut sessions = self.state.sessions.lock().await;
                    if let Some(meta) = sessions.get_mut(&session_id) {
                        if meta.attempt.as_deref() == Some(attempt.as_str()) {
                            meta.reset_turn();
                        }
                    }
                }
                cancel_guard.armed = false;
                return Err(failure_with_tail(&failure, &self.state.stderr));
            }
            Err(_) => {
                drop(gate_tx);
                {
                    let mut sessions = self.state.sessions.lock().await;
                    if let Some(meta) = sessions.get_mut(&session_id) {
                        if meta.attempt.as_deref() == Some(attempt.as_str()) {
                            meta.reset_turn();
                        }
                    }
                }
                cancel_guard.armed = false;
                return Err(AdapterError::Transport(
                    "the ACP agent connection closed before sending the prompt".into(),
                ));
            }
        }

        let summary = {
            let mut sessions = self.state.sessions.lock().await;
            sessions.get_mut(&session_id).map(|meta| {
                if meta.title.trim().is_empty() {
                    meta.title = fallback_session_title(&text);
                }
                self.summarize(meta)
            })
        };
        let row = self.state.history.append(
            &session_id,
            HistoryMessage {
                message_id: String::new(),
                origin_attempt: None,
                delivery_id: Some(request_id.to_string()),
                role: "user".into(),
                authored_at_unix_ms: now_unix_ms(),
                text: text.clone(),
                blocks: vec![HistoryBlock::Text { text: text.clone() }],
            },
        );
        self.state.history.set_running(&session_id, true);
        self.publish(SourceEvent::HistoryBatch {
            session: session.clone(),
            from: None,
            messages: vec![row.message.clone()],
            cursor: row.cursor.clone(),
        });
        self.publish(SourceEvent::Live {
            session: session.clone(),
            attempt,
            update: LiveUpdate::Started {
                turn: row.seq.min(u32::MAX as u64) as u32,
                step: 0,
            },
        });
        self.publish(SourceEvent::RunPhaseChanged {
            session: session.clone(),
            running: true,
        });
        self.publish_activity(ActivityEvent::RunPhaseChanged {
            session: session.clone(),
            running: true,
        });
        if let Some(summary) = summary {
            self.publish(SourceEvent::SessionUpserted(summary));
        }
        cancel_guard.armed = false;
        let _ = gate_tx.send(());
        let _ = ready_tx.send(());

        Ok(ExecutionOutcome::Confirmed(
            Receipt::new(format!("acp-prompt:{}", row.seq)).with_message(
                row.message.message_id,
                row.cursor.0,
                self.state.profile.clone(),
            ),
        ))
    }

    async fn interrupt(&self, session: &NativeSessionId) -> Result<ExecutionOutcome, AdapterError> {
        let session_id = session.0.clone();
        {
            let mut sessions = self.state.sessions.lock().await;
            let Some(meta) = sessions.get_mut(&session_id) else {
                return Ok(ExecutionOutcome::Rejected {
                    code: RejectCode::NotFound,
                    detail: "no ACP session is loaded for this id".into(),
                });
            };
            if !meta.running {
                return Ok(ExecutionOutcome::Rejected {
                    code: RejectCode::Conflict,
                    detail: "no agent turn is running on this session".into(),
                });
            }
            meta.cancelling = true;
        }
        // `session/cancel` is a notification: the agent answers by settling the
        // outstanding `session/prompt` request with `cancelled`.
        match self
            .rpc
            .notify(method::SESSION_CANCEL, protocol::cancel_params(&session_id))
            .await
        {
            Ok(()) => {
                // ACP v1 requires the client to answer every pending
                // `session/request_permission` with `cancelled` when it cancels
                // a turn. Waiting for the prompt to settle would deadlock an
                // agent that is blocked on that reply.
                let pending = self
                    .state
                    .approvals
                    .drain_session(&NativeSessionId(session_id.clone()));
                if !pending.is_empty() {
                    for resolution in pending {
                        let _ = self
                            .rpc
                            .respond(&resolution.upstream_id, resolution.outcome.to_wire())
                            .await;
                        self.publish(SourceEvent::ApprovalResolved {
                            native_id: resolution.native_id,
                        });
                    }
                    self.publish_activity(ActivityEvent::AttentionChanged {
                        session: NativeSessionId(session_id.clone()),
                    });
                }
                Ok(ExecutionOutcome::Confirmed(Receipt::new(format!(
                    "acp-cancel:{session_id}"
                ))))
            }
            Err(failure) => Ok(ExecutionOutcome::Unknown {
                detail: format!("session/cancel was not written: {}", failure.detail()),
            }),
        }
    }

    async fn set_model(
        &self,
        session: &NativeSessionId,
        model: &str,
        effort: Option<&str>,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let model = normalize_model_id(&self.state.profile, model);
        let session_id = session.0.clone();
        self.ensure_session_loaded(&session_id).await?;
        // ACP v1 has no `session/set_model`: the model is a session configuration
        // option selected with `session/set_config_option`. Only when the agent
        // exposes no model selector does the adapter try the legacy extension
        // verb some early agents shipped.
        let (model_config_id, thought_level_id) = {
            let sessions = self.state.sessions.lock().await;
            let meta = sessions
                .get(&session_id)
                .ok_or(AdapterError::Rejected(RejectCode::NotFound))?;
            (
                protocol::model_config_option(&meta.config_options)
                    .and_then(|option| option.id().map(str::to_string)),
                protocol::thought_level_config_option(&meta.config_options)
                    .and_then(|option| option.id().map(str::to_string)),
            )
        };
        // The canonical selector first; the legacy verb is the fallback for an
        // agent that advertises a model option it never implemented, or that
        // exposes no selector at all.
        let selected = match model_config_id {
            Some(config_id) => match self.set_config_option(&session_id, &config_id, model).await {
                Ok(()) => true,
                Err(AdapterError::Unsupported) => false,
                Err(error) => return Err(error),
            },
            None => false,
        };
        if !selected {
            let reply = self
                .rpc
                .request(
                    method::SESSION_SET_MODEL,
                    protocol::set_model_params(&session_id, model),
                )
                .await;
            match reply {
                Ok(Ok(_)) => {}
                Ok(Err(error)) if error.code == protocol::METHOD_NOT_FOUND => {
                    return Err(AdapterError::Unsupported)
                }
                Ok(Err(error))
                    if protocol::is_authentication_error(
                        error.code,
                        &error.message,
                        error.data.as_ref(),
                    ) =>
                {
                    return Err(AdapterError::Unauthorized)
                }
                Ok(Err(error)) => return Err(AdapterError::Protocol(error.message)),
                Err(failure) => return Err(failure_with_tail(&failure, &self.state.stderr)),
            }
        }
        if let Some(effort) = effort {
            // An agent that exposes no thought-level selector still gets the
            // model change: a missing selector is not a failed switch.
            let config_id = thought_level_id
                .as_deref()
                .unwrap_or(protocol::THOUGHT_LEVEL_CONFIG_ID);
            match self.set_config_option(&session_id, config_id, effort).await {
                Ok(()) => {}
                Err(AdapterError::Unsupported) => {}
                Err(error) => return Err(error),
            }
        }
        {
            let mut sessions = self.state.sessions.lock().await;
            if let Some(meta) = sessions.get_mut(&session_id) {
                meta.selected_model = Some(model.to_string());
                if let Some(effort) = effort {
                    meta.selected_effort = Some(effort.to_string());
                }
            }
        }
        self.publish_summary(&session_id).await;
        let mut receipt = Receipt::new(format!("acp-model:{session_id}"));
        receipt.model_selection = Some(Box::new(ModelSelectionReceipt {
            provider: self.state.profile.clone(),
            model: model.to_string(),
            effort: effort.map(str::to_string),
            effect_scope: "session".into(),
            default_persistence: "session".into(),
        }));
        Ok(ExecutionOutcome::Confirmed(receipt))
    }

    /// Set one session configuration option, mapping protocol failures.
    ///
    /// `Unsupported` means the verb itself is absent; every other failure is
    /// returned as-is so the caller can distinguish it.
    async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<(), AdapterError> {
        let reply = self
            .rpc
            .request(
                method::SESSION_SET_CONFIG_OPTION,
                protocol::set_config_option_params(session_id, config_id, value),
            )
            .await;
        match reply {
            Ok(Ok(reply_value)) => {
                let mut sessions = self.state.sessions.lock().await;
                if let Some(meta) = sessions.get_mut(session_id) {
                    if let Some(options) = reply_value
                        .get("configOptions")
                        .and_then(|v| serde_json::from_value::<Vec<ConfigOption>>(v.clone()).ok())
                        .filter(|options| !options.is_empty())
                    {
                        meta.config_options = options;
                        sync_selectors_from_config(meta);
                    }
                    apply_config_option(meta, config_id, value);
                }
                Ok(())
            }
            Ok(Err(error)) if error.code == protocol::METHOD_NOT_FOUND => {
                Err(AdapterError::Unsupported)
            }
            Ok(Err(error))
                if protocol::is_authentication_error(
                    error.code,
                    &error.message,
                    error.data.as_ref(),
                ) =>
            {
                Err(AdapterError::Unauthorized)
            }
            Ok(Err(error)) => Err(AdapterError::Protocol(error.message)),
            Err(failure) => Err(failure_with_tail(&failure, &self.state.stderr)),
        }
    }

    /// Close the transport from a test without dropping the connection.
    #[cfg(test)]
    pub(crate) fn close_for_test(&self) {
        self.rpc.close();
    }

    fn child_alive(&self) -> bool {
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_mut() {
            None => true,
            Some(child) => matches!(child.try_wait(), Ok(None)),
        }
    }

    fn build_model_catalog(&self, meta: &SessionMeta) -> Result<ModelCatalog, AdapterError> {
        let efforts = effort_levels(&meta.config_options);
        let default_effort = meta.selected_effort.clone().or_else(|| {
            protocol::thought_level_config_option(&meta.config_options)
                .and_then(|option| option.current_value.clone())
        });
        let mut models: Vec<ModelOption> = meta
            .models
            .iter()
            .filter_map(|model| {
                let id = model.model_id.clone().filter(|id| !id.is_empty())?;
                Some(ModelOption {
                    label: model.name.clone().unwrap_or_else(|| id.clone()),
                    id,
                    efforts: efforts.clone(),
                    default_effort: default_effort.clone(),
                })
            })
            .collect();
        if models.is_empty() {
            models = models_from_config(&meta.config_options);
        }
        if models.is_empty() {
            return Err(AdapterError::Unsupported);
        }
        for model in &mut models {
            if model.efforts.is_empty() {
                model.efforts = efforts.clone();
            }
            if model.default_effort.is_none() {
                model.default_effort = default_effort.clone();
            }
        }
        let selected = meta.selected_model.clone().or_else(|| {
            protocol::model_config_option(&meta.config_options)
                .and_then(|option| option.current_value.clone())
        });
        let default_selection = selected
            .or_else(|| models.first().map(|model| model.id.clone()))
            .map(|model| whalerein_hub::types::ModelChoice {
                provider: self.state.profile.clone(),
                model,
                effort: meta.selected_effort.clone(),
            });
        Ok(ModelCatalog {
            groups: vec![ModelGroup {
                id: self.state.profile.clone(),
                name: self.state.profile_label.clone(),
                models,
            }],
            default_selection,
            failures: Vec::new(),
            effect_scope: Some("session".into()),
        })
    }
}

#[async_trait]
impl whalerein_hub::AgentConnection for AcpConnection {
    fn identity(&self) -> &InstanceIdentity {
        &self.identity
    }

    fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    fn is_closed(&self) -> bool {
        !self.rpc.is_alive() || !self.child_alive()
    }

    async fn probe_live(&self) -> bool {
        // Liveness is the child process and its stream, never an optional verb:
        // an agent that does not implement `session/list` is still live.
        !self.is_closed()
    }

    async fn shutdown(&self) {
        if self.closing.swap(true, Ordering::AcqRel) {
            return;
        }
        self.rpc.fail_pending();
        let child = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        shutdown_parts(&self.state, &self.rpc, child).await;
    }

    async fn list_sessions(
        &self,
        cursor: Option<String>,
    ) -> Result<whalerein_hub::types::SessionPage, AdapterError> {
        if whalerein_hub::AgentConnection::is_closed(self) {
            // A closed transport is never a live incarnation: the supervisor
            // must reattach instead of trusting a cached inventory.
            return Err(AdapterError::Transport(
                "the ACP agent connection is closed".into(),
            ));
        }
        if self.state.capabilities.session_capabilities.list {
            let params = match &cursor {
                Some(cursor) => serde_json::json!({ "cursor": cursor }),
                None => serde_json::json!({}),
            };
            match self.rpc.request(method::SESSION_LIST, params).await {
                Ok(Ok(value)) => {
                    let mut list: SessionListResult = protocol::decode_object(value);
                    let next_cursor = list
                        .next_cursor
                        .take()
                        .filter(|cursor| !cursor.trim().is_empty());
                    let truncated = list.sessions.len() > SESSION_PAGE_SIZE;
                    let mut sessions =
                        Vec::with_capacity(list.sessions.len().min(SESSION_PAGE_SIZE));
                    {
                        let mut known = self.state.sessions.lock().await;
                        for info in list.sessions.drain(..).take(SESSION_PAGE_SIZE) {
                            let Some(session_id) = info.session_id.filter(|id| !id.is_empty())
                            else {
                                continue;
                            };
                            let updated_at_unix_ms = info.updated_at.map(|value| {
                                if value < 10_000_000_000 {
                                    value.saturating_mul(1000)
                                } else {
                                    value
                                }
                            });
                            let meta = known
                                .entry(session_id.clone())
                                .or_insert_with(|| SessionMeta::new(&session_id));
                            if info.cwd.is_some() {
                                meta.cwd = info.cwd;
                            }
                            if let Some(title) = info.title.filter(|t| !t.trim().is_empty()) {
                                meta.title = history::clamp_text(title);
                            }
                            if let Some(ts) = updated_at_unix_ms {
                                meta.updated_at_unix_ms = ts;
                            } else if meta.updated_at_unix_ms == 0 {
                                meta.updated_at_unix_ms = now_unix_ms();
                            }
                            sessions.push(self.summarize(meta));
                        }
                    }
                    sessions.sort_by(|left, right| {
                        right
                            .updated_at_unix_ms
                            .cmp(&left.updated_at_unix_ms)
                            .then_with(|| left.native_id.0.cmp(&right.native_id.0))
                    });
                    // Forward the agent's own page cursor: a device with more
                    // sessions than one page must never be reported as a
                    // complete inventory.
                    let completeness = if next_cursor.is_some() || truncated {
                        Completeness::Partial
                    } else {
                        Completeness::Complete
                    };
                    return Ok(whalerein_hub::types::SessionPage {
                        sessions,
                        next_cursor,
                        completeness,
                    });
                }
                Ok(Err(error)) if error.code == protocol::METHOD_NOT_FOUND => {
                    // Advertised but unimplemented: fall through to the local
                    // inventory instead of failing the whole list.
                }
                Ok(Err(error))
                    if protocol::is_authentication_error(
                        error.code,
                        &error.message,
                        error.data.as_ref(),
                    ) =>
                {
                    return Err(AdapterError::Unauthorized)
                }
                Ok(Err(error)) => return Err(AdapterError::Protocol(error.message)),
                Err(failure) => return Err(failure_with_tail(&failure, &self.state.stderr)),
            }
        }
        let sessions = self.state.sessions.lock().await;
        let mut inventory: Vec<SessionSummary> =
            sessions.values().map(|meta| self.summarize(meta)).collect();
        drop(sessions);
        inventory.sort_by(|left, right| {
            right
                .updated_at_unix_ms
                .cmp(&left.updated_at_unix_ms)
                .then_with(|| left.native_id.0.cmp(&right.native_id.0))
        });
        Ok(whalerein_hub::types::SessionPage {
            sessions: inventory,
            next_cursor: None,
            completeness: Completeness::Complete,
        })
    }

    async fn read_history(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.read_history_at(session, cursor, None, limit).await
    }

    async fn read_history_at(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.read_history_budgeted(session, cursor, cut, limit, 0)
            .await
    }

    async fn read_history_budgeted(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<HistoryPage, AdapterError> {
        self.ensure_session_loaded(&session.0).await?;
        {
            let sessions = self.state.sessions.lock().await;
            if !sessions.contains_key(&session.0) {
                return Err(AdapterError::Rejected(RejectCode::NotFound));
            }
        }
        self.state.history.read_budgeted(
            &session.0,
            cursor.as_ref(),
            cut.as_ref(),
            limit,
            max_bytes,
        )
    }

    async fn read_state(&self, session: &NativeSessionId) -> Result<RuntimeState, AdapterError> {
        if whalerein_hub::AgentConnection::is_closed(self) {
            return Err(AdapterError::Transport(
                "the ACP agent connection is closed".into(),
            ));
        }
        if session.0.is_empty() {
            return Err(AdapterError::Rejected(RejectCode::NotFound));
        }
        self.ensure_session_loaded(&session.0).await?;
        let sessions = self.state.sessions.lock().await;
        let meta = sessions
            .get(&session.0)
            .ok_or(AdapterError::Rejected(RejectCode::NotFound))?;
        let choice = meta
            .selected_model
            .as_ref()
            .map(|model| whalerein_hub::types::ModelChoice {
                provider: self.state.profile.clone(),
                model: model.clone(),
                effort: meta.selected_effort.clone(),
            });
        Ok(RuntimeState {
            session: session.clone(),
            phase: if meta.cancelling {
                "cancelling".into()
            } else if meta.running {
                "running".into()
            } else {
                "idle".into()
            },
            turn: meta.turn.clone().map(NativeTurnId),
            // The Hub projects a bare selection as `provider/model`; qualify it
            // with the profile so the fallback projection matches the catalog's
            // provider instead of reporting an empty one.
            selected_model: meta
                .selected_model
                .as_ref()
                .map(|model| format!("{}/{model}", self.state.profile)),
            selected_effort: meta.selected_effort.clone(),
            model_read: choice.map(|choice| whalerein_hub::types::SessionModel {
                pending: Some(choice.clone()),
                last_used: None,
                default_selection: None,
                default_is_fallback: false,
                next: Some(choice),
                pending_known: true,
            }),
        })
    }

    async fn watch(
        &self,
        session: &NativeSessionId,
        interests: Interests,
    ) -> Result<WatchStream, AdapterError> {
        let mut receiver = self.state.events.subscribe();
        self.ensure_session_loaded(&session.0).await?;
        let mut cursor = self.state.history.head(&session.0);
        let (sender, events) = mpsc::channel(256);
        // Opening batch: pins the exact cut this watch starts from, so a client
        // that attaches mid-turn never re-renders committed history.
        sender
            .try_send(SourceEvent::HistoryBatch {
                session: session.clone(),
                from: None,
                messages: Vec::new(),
                cursor: cursor.clone(),
            })
            .map_err(|_| AdapterError::Internal("watch channel is unavailable".into()))?;
        let baseline = cursor.clone();
        let session = session.clone();
        let rpc = Arc::clone(&self.rpc);
        tokio::spawn(async move {
            let mut grace_deadline: Option<tokio::time::Instant> = None;
            loop {
                let event = tokio::select! {
                    event = receiver.recv() => event,
                    _ = sender.closed() => break,
                    _ = rpc.wait_closed(), if grace_deadline.is_none() => {
                        grace_deadline =
                            Some(tokio::time::Instant::now() + CLOSING_GRACE);
                        continue;
                    }
                    _ = tokio::time::sleep_until(
                        grace_deadline.unwrap_or_else(tokio::time::Instant::now),
                    ), if grace_deadline.is_some() => break,
                };
                match event {
                    Ok(mut event) => {
                        if !event_matches(&event, &session, interests) {
                            continue;
                        }
                        if let SourceEvent::HistoryBatch {
                            from, cursor: next, ..
                        } = &mut event
                        {
                            // A batch at or behind the forwarded cut was already
                            // delivered to this watch.
                            match (history::parse_seq(next), history::parse_seq(&cursor)) {
                                (Some(next), Some(current)) if next <= current => continue,
                                _ => {}
                            }
                            *from = Some(cursor.clone());
                            cursor = next.clone();
                        }
                        if sender.send(event).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        if sender
                            .send(SourceEvent::Gap {
                                scope: session.0.clone(),
                                reason: format!("watch skipped {skipped} events"),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(WatchStream {
            baseline: Some(baseline),
            events,
        })
    }

    async fn watch_activity(&self) -> Result<mpsc::Receiver<ActivityEvent>, AdapterError> {
        let mut receiver = self.state.activity.subscribe();
        let (sender, events) = mpsc::channel(256);
        let rpc = Arc::clone(&self.rpc);
        tokio::spawn(async move {
            let mut grace_deadline: Option<tokio::time::Instant> = None;
            loop {
                let event = tokio::select! {
                    event = receiver.recv() => event,
                    _ = sender.closed() => break,
                    _ = rpc.wait_closed(), if grace_deadline.is_none() => {
                        grace_deadline =
                            Some(tokio::time::Instant::now() + CLOSING_GRACE);
                        continue;
                    }
                    _ = tokio::time::sleep_until(
                        grace_deadline.unwrap_or_else(tokio::time::Instant::now),
                    ), if grace_deadline.is_some() => break,
                };
                match event {
                    Ok(event) => {
                        if sender.send(event).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        if sender
                            .send(ActivityEvent::Gap {
                                reason: format!("activity stream skipped {skipped} events"),
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(events)
    }

    async fn models(&self, session: &NativeSessionId) -> Result<ModelCatalog, AdapterError> {
        if session.0.is_empty() {
            // Agent-level `ListModels` (no target session): never insert a
            // phantom empty session or send `session/load { sessionId: "" }`.
            // Reuse the most recently updated loaded session that has models.
            let sessions = self.state.sessions.lock().await;
            let meta = sessions
                .values()
                .filter(|meta| {
                    !meta.models.is_empty() || !models_from_config(&meta.config_options).is_empty()
                })
                .max_by_key(|meta| meta.updated_at_unix_ms)
                .ok_or(AdapterError::Unsupported)?;
            return self.build_model_catalog(meta);
        }
        self.ensure_session_loaded(&session.0).await?;
        let sessions = self.state.sessions.lock().await;
        let Some(meta) = sessions.get(&session.0) else {
            return Err(AdapterError::Rejected(RejectCode::NotFound));
        };
        self.build_model_catalog(meta)
    }

    async fn create_session(&self, request: CreateRequest) -> Result<CreatedSession, AdapterError> {
        if request.preferred_session.is_some() {
            return Err(AdapterError::Unsupported);
        }
        // ACP has no workspace concept; a client workspace is refused instead of
        // being silently dropped.
        if request
            .workspace
            .as_deref()
            .is_some_and(|workspace| !workspace.trim().is_empty())
        {
            return Err(AdapterError::Rejected(RejectCode::Unsupported));
        }
        if request
            .preset
            .as_deref()
            .is_some_and(|preset| !preset.trim().is_empty())
        {
            return Err(AdapterError::Rejected(RejectCode::Unsupported));
        }
        let cwd = request
            .cwd
            .filter(|cwd| !cwd.trim().is_empty())
            .or_else(|| {
                self.state
                    .default_cwd
                    .as_ref()
                    .map(|cwd| cwd.display().to_string())
            })
            .or_else(home_dir)
            .ok_or_else(|| {
                AdapterError::AttachmentRejected(
                    "no working directory is available to start an ACP session".into(),
                )
            })?;
        let reply = self
            .rpc
            .request(method::SESSION_NEW, protocol::new_session_params(&cwd))
            .await;
        let result: NewSessionResult = match reply {
            Ok(Ok(value)) => protocol::decode_object(value),
            Ok(Err(error))
                if protocol::is_authentication_error(
                    error.code,
                    &error.message,
                    error.data.as_ref(),
                ) =>
            {
                return Err(AdapterError::Unauthorized)
            }
            Ok(Err(error)) => return Err(AdapterError::Protocol(error.message)),
            Err(failure) => return Err(failure_with_tail(&failure, &self.state.stderr)),
        };
        let session_id = result
            .session_id
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AdapterError::Protocol("session/new returned no session id".into()))?;
        let title = {
            let mut sessions = self.state.sessions.lock().await;
            let meta = sessions
                .entry(session_id.clone())
                .or_insert_with(|| SessionMeta::new(&session_id));
            meta.cwd = Some(cwd);
            meta.loaded = true;
            meta.created_here = true;
            meta.updated_at_unix_ms = now_unix_ms();
            meta.models = result
                .models
                .iter()
                .filter_map(decode_agent_model)
                .collect();
            meta.config_options = result.config_options;
            meta.selected_mode = result
                .modes
                .as_ref()
                .and_then(|modes| modes.current_mode_id.clone());
            seed_selectors_from_config(meta);
            meta.title.clone()
        };
        self.state.history.touch_session(&session_id);
        self.publish_summary(&session_id).await;
        Ok(CreatedSession {
            native_id: NativeSessionId(session_id),
            title: if title.trim().is_empty() {
                "New session".to_string()
            } else {
                title
            },
            warning: None,
        })
    }

    async fn approvals(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<ApprovalRequest>, AdapterError> {
        // An expired permission is no longer answerable, so settle the blocked
        // agent with `cancelled` and tell every watcher it is gone instead of
        // letting a stale prompt linger on a client that is not polling.
        let expired = self.state.approvals.prune_expired();
        for resolution in expired {
            let _ = self
                .rpc
                .respond(&resolution.upstream_id, resolution.outcome.to_wire())
                .await;
            self.publish(SourceEvent::ApprovalResolved {
                native_id: resolution.native_id,
            });
            self.publish_activity(ActivityEvent::AttentionChanged {
                session: resolution.session,
            });
        }
        Ok(self.state.approvals.snapshot(session))
    }

    async fn execute(&self, command: NativeCommand) -> Result<ExecutionOutcome, AdapterError> {
        match command {
            NativeCommand::Send {
                request_id,
                session,
                input,
            } => self.send(&request_id, &session, &input).await,
            NativeCommand::Interrupt { session, .. } => self.interrupt(&session).await,
            NativeCommand::SetModel {
                session,
                model,
                effort,
            } => self.set_model(&session, &model, effort.as_deref()).await,
            // ACP defines no fork, queue or attachment verbs. The adapter never
            // emulates them.
            NativeCommand::Fork { .. }
            | NativeCommand::QueueList { .. }
            | NativeCommand::QueueEdit { .. }
            | NativeCommand::QueueRemove { .. }
            | NativeCommand::QueuePromote { .. }
            | NativeCommand::AttachmentOpen { .. }
            | NativeCommand::AttachmentPull { .. }
            | NativeCommand::AttachmentClose { .. } => Err(AdapterError::Unsupported),
        }
    }

    async fn resolve_approval(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let resolution = match self.state.approvals.resolve(request, decision) {
            Ok(resolution) => resolution,
            Err(crate::approval::ResolveFailure::Expired(cancelled)) => {
                let _ = self
                    .rpc
                    .respond(&cancelled.upstream_id, cancelled.outcome.to_wire())
                    .await;
                self.publish(SourceEvent::ApprovalResolved {
                    native_id: cancelled.native_id,
                });
                self.publish_activity(ActivityEvent::AttentionChanged {
                    session: cancelled.session,
                });
                return Ok(ExecutionOutcome::Rejected {
                    code: RejectCode::Expired,
                    detail: "the approval expired".into(),
                });
            }
            Err(crate::approval::ResolveFailure::Rejected(code)) => {
                return Ok(ExecutionOutcome::Rejected {
                    code,
                    detail: "the approval is no longer pending".into(),
                })
            }
        };
        let receipt = Receipt::new(format!("acp-approval:{}", resolution.native_id));
        match self
            .rpc
            .respond(&resolution.upstream_id, resolution.outcome.to_wire())
            .await
        {
            Ok(()) => {
                self.publish(SourceEvent::ApprovalResolved {
                    native_id: resolution.native_id,
                });
                self.publish_activity(ActivityEvent::AttentionChanged {
                    session: resolution.session,
                });
                Ok(ExecutionOutcome::Confirmed(receipt))
            }
            // The one-shot reply is already spent. The request must not be
            // retried, because the native one-shot was already answered.
            Err(failure) => Ok(ExecutionOutcome::Unknown {
                detail: format!("the approval reply was not written: {}", failure.detail()),
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Turn sealing
// ---------------------------------------------------------------------------

/// One prompt turn's outcome, captured before it is sealed.
struct TurnOutcome {
    committed: bool,
    notice: Option<(NoticeCategory, NoticeState, String)>,
}

/// Await one `session/prompt`, then hand settlement to the dispatch loop.
///
/// Sealing must observe every `session/update` that arrived before the prompt
/// response, so it cannot run on this task: the settlement is posted onto the
/// connection's FIFO dispatch queue and runs after those frames.
#[allow(clippy::too_many_arguments)]
async fn run_prompt(
    state: Arc<State>,
    rpc: Arc<RpcClient>,
    session_id: String,
    attempt: String,
    turn_seq: u64,
    text: String,
    write_ack: tokio::sync::oneshot::Sender<Result<(), RpcFailure>>,
    mut ready: tokio::sync::oneshot::Receiver<()>,
) {
    let params = protocol::prompt_params(&session_id, &[PromptBlock::text(text)]);
    let mut is_ready = false;
    let reply = {
        let mut prompt_fut = Box::pin(rpc.request_with_write_ack(
            method::SESSION_PROMPT,
            params,
            state.prompt_timeout,
            write_ack,
        ));
        loop {
            tokio::select! {
                reply = &mut prompt_fut => break reply,
                ready_res = &mut ready, if !is_ready => {
                    match ready_res {
                        Ok(()) => {
                            is_ready = true;
                        }
                        Err(_) => {
                            // `send()` rolled back or was cancelled before committing.
                            drop(prompt_fut);
                            cleanup_cancelled_send(&state, &rpc, &session_id, &attempt, turn_seq, true).await;
                            return;
                        }
                    }
                }
            }
        }
    };
    if !is_ready && ready.await.is_err() {
        cleanup_cancelled_send(&state, &rpc, &session_id, &attempt, turn_seq, reply.is_ok()).await;
        return;
    }
    let mut outcome = TurnOutcome {
        committed: false,
        notice: None,
    };
    match reply {
        Ok(Ok(value)) => {
            let result: PromptResult = protocol::decode_object(value);
            let stop = result.stop_reason();
            outcome.committed = stop.committed();
            if let Some(summary) = stop.notice_summary() {
                let category = if stop == StopReason::MaxTokens {
                    NoticeCategory::MaxOutput
                } else {
                    NoticeCategory::Turn
                };
                outcome.notice = Some((category, NoticeState::Reached, summary.to_string()));
            }
        }
        Ok(Err(error)) => {
            let summary = if protocol::is_authentication_error(
                error.code,
                &error.message,
                error.data.as_ref(),
            ) {
                "Sign in to the agent before sending a message."
            } else {
                "The agent rejected this turn."
            };
            outcome.notice = Some((
                NoticeCategory::Turn,
                NoticeState::Failed,
                summary.to_string(),
            ));
        }
        Err(RpcFailure::Closed) | Err(RpcFailure::Io(_)) => {
            outcome.notice = Some((
                NoticeCategory::Turn,
                NoticeState::Failed,
                "The agent connection ended before this turn finished.".to_string(),
            ));
        }
        Err(RpcFailure::Timeout) => {
            outcome.notice = Some((
                NoticeCategory::Turn,
                NoticeState::Failed,
                "The agent did not answer this turn in time.".to_string(),
            ));
        }
        Err(RpcFailure::Protocol(detail)) => {
            outcome.notice = Some((
                NoticeCategory::Turn,
                NoticeState::Failed,
                format!("The agent connection reported a protocol error: {detail}"),
            ));
        }
    }
    let incoming = Arc::clone(&state).incoming.clone();
    let work: BoxedWork = Box::pin(seal_turn(state, rpc, session_id, attempt, outcome));
    // A closed queue means the connection is gone; there is nothing to seal.
    let _ = incoming.send(Incoming::Work(work));
}

/// Seal one turn exactly once, on the dispatch loop.
///
/// Runs after every `session/update` the reader forwarded before the prompt
/// response, so the committed message and `Live::Ended` see the full output.
async fn seal_turn(
    state: Arc<State>,
    rpc: Arc<RpcClient>,
    session_id: String,
    attempt: String,
    outcome: TurnOutcome,
) {
    let TurnOutcome {
        mut committed,
        notice,
    } = outcome;
    let blocks = {
        let mut sessions = state.sessions.lock().await;
        let Some(meta) = sessions.get_mut(&session_id) else {
            return;
        };
        let mut blocks: Vec<HistoryBlock> = std::mem::take(&mut meta.blocks)
            .into_iter()
            .map(|block| match block.kind {
                LiveBlockKind::Text => HistoryBlock::Text { text: block.text },
                LiveBlockKind::Reasoning => HistoryBlock::Reasoning { text: block.text },
            })
            .collect();
        let cancelled = meta.cancelling;
        meta.reset_turn();
        meta.updated_at_unix_ms = now_unix_ms();
        // A cancelled turn is never a committed turn, even when the agent's
        // partial output arrived first.
        if cancelled {
            committed = false;
        }
        if let Some((category, state_, summary)) = notice {
            blocks.push(HistoryBlock::Notice(NoticeContent {
                category,
                state: state_,
                summary: Some(summary),
            }));
        }
        blocks
    };
    state.history.set_running(&session_id, false);

    if !blocks.is_empty() {
        let text: String = blocks
            .iter()
            .filter_map(|block| match block {
                HistoryBlock::Text { text } | HistoryBlock::Reasoning { text } => {
                    Some(text.clone())
                }
                HistoryBlock::Notice(notice) => notice.summary.clone(),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let row = state.history.append(
            &session_id,
            HistoryMessage {
                message_id: String::new(),
                origin_attempt: Some(attempt.clone()),
                delivery_id: None,
                role: "assistant".into(),
                authored_at_unix_ms: now_unix_ms(),
                text,
                blocks,
            },
        );
        let _ = state.events.send(SourceEvent::HistoryBatch {
            session: NativeSessionId(session_id.clone()),
            from: None,
            messages: vec![row.message],
            cursor: row.cursor,
        });
    }
    let _ = state.events.send(SourceEvent::Live {
        session: NativeSessionId(session_id.clone()),
        attempt,
        update: LiveUpdate::Ended {
            committed,
            committed_seq: None,
        },
    });
    let _ = state.events.send(SourceEvent::RunPhaseChanged {
        session: NativeSessionId(session_id.clone()),
        running: false,
    });
    let _ = state.activity.send(ActivityEvent::TurnEnded {
        session: NativeSessionId(session_id.clone()),
        committed,
    });
    let _ = state.activity.send(ActivityEvent::RunPhaseChanged {
        session: NativeSessionId(session_id.clone()),
        running: false,
    });
    let pending = state
        .approvals
        .drain_session(&NativeSessionId(session_id.clone()));
    if !pending.is_empty() {
        for resolution in pending {
            let _ = rpc
                .respond(&resolution.upstream_id, resolution.outcome.to_wire())
                .await;
            let _ = state.events.send(SourceEvent::ApprovalResolved {
                native_id: resolution.native_id,
            });
        }
        let _ = state.activity.send(ActivityEvent::AttentionChanged {
            session: NativeSessionId(session_id),
        });
    }
}

// ---------------------------------------------------------------------------
// Replay folding
// ---------------------------------------------------------------------------

fn push_replay_block(meta: &mut SessionMeta, kind: LiveBlockKind, text: &str) {
    let target = match kind {
        LiveBlockKind::Text => HistoryBlock::Text {
            text: String::new(),
        },
        LiveBlockKind::Reasoning => HistoryBlock::Reasoning {
            text: String::new(),
        },
    };
    match (meta.replay_blocks.last_mut(), target) {
        (Some(HistoryBlock::Text { text: existing }), HistoryBlock::Text { .. })
        | (Some(HistoryBlock::Reasoning { text: existing }), HistoryBlock::Reasoning { .. }) => {
            existing.push_str(text);
        }
        _ => meta.replay_blocks.push(match kind {
            LiveBlockKind::Text => HistoryBlock::Text {
                text: text.to_string(),
            },
            LiveBlockKind::Reasoning => HistoryBlock::Reasoning {
                text: text.to_string(),
            },
        }),
    }
}

fn flush_replay_user(meta: &mut SessionMeta, session_id: &str, history: &HistoryStore) {
    let Some(text) = meta.replay_user_text.take() else {
        return;
    };
    if text.trim().is_empty() {
        return;
    }
    history.append(
        session_id,
        HistoryMessage {
            message_id: String::new(),
            origin_attempt: None,
            delivery_id: None,
            role: "user".into(),
            authored_at_unix_ms: 0,
            text: text.clone(),
            blocks: vec![HistoryBlock::Text { text }],
        },
    );
}

fn flush_replay_assistant(meta: &mut SessionMeta, session_id: &str, history: &HistoryStore) {
    flush_replay_user(meta, session_id, history);
    if meta.replay_blocks.is_empty() {
        return;
    }
    let blocks = std::mem::take(&mut meta.replay_blocks);
    let text = blocks
        .iter()
        .filter_map(|block| match block {
            HistoryBlock::Text { text } | HistoryBlock::Reasoning { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    history.append(
        session_id,
        HistoryMessage {
            message_id: String::new(),
            origin_attempt: None,
            delivery_id: None,
            role: "assistant".into(),
            authored_at_unix_ms: 0,
            text,
            blocks,
        },
    );
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn failure_to_error(failure: &RpcFailure) -> AdapterError {
    match failure {
        RpcFailure::Closed | RpcFailure::Io(_) | RpcFailure::Timeout => {
            AdapterError::Transport(failure.detail())
        }
        RpcFailure::Protocol(detail) => AdapterError::Protocol(detail.clone()),
    }
}

/// A transport failure plus the agent's own redacted stderr tail when it kept
/// one.
///
/// The tail is diagnostic only: [`StderrTail`] strips every line that could
/// carry a credential and bounds the excerpt, and it is never placed on the
/// routed wire.
fn failure_with_tail(failure: &RpcFailure, stderr: &StderrTail) -> AdapterError {
    match stderr.excerpt() {
        Some(tail) => {
            AdapterError::Transport(format!("{} (agent stderr: {tail})", failure.detail()))
        }
        None => failure_to_error(failure),
    }
}

fn home_dir() -> Option<String> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).display().to_string())
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|home| !home.is_empty())
                .map(|home| PathBuf::from(home).display().to_string())
        })
}

/// The prompt text one Hub send carries.
///
/// Inline images are refused rather than silently dropped: this adapter
/// advertises no attachment support, so accepting them would claim a capability
/// it does not have. Host-staged files and path references become `@path`
/// mentions the agent reads itself.
fn turn_input_text(input: &TurnInput) -> Result<String, AdapterError> {
    let mut prompt = match input {
        TurnInput::Text(text) => text.clone(),
        TurnInput::WithImages { text, images } => {
            reject_images(images)?;
            text.clone()
        }
        TurnInput::Deliver { text, images, .. } => {
            reject_images(images)?;
            text.clone()
        }
        TurnInput::Steer { text, .. } => text.clone(),
        TurnInput::Content {
            text,
            images,
            files,
            remote_refs,
            ..
        } => {
            reject_images(images)?;
            let mut prompt = text.clone();
            for file in files {
                prompt.push_str(&mention(&file.path));
            }
            for reference in remote_refs {
                prompt.push_str(&mention(&reference.path));
            }
            prompt
        }
    };
    prompt = history::clamp_text(std::mem::take(&mut prompt));
    Ok(prompt)
}

fn reject_images(images: &[whalerein_hub::types::InputImage]) -> Result<(), AdapterError> {
    if images.is_empty() {
        Ok(())
    } else {
        Err(AdapterError::Rejected(RejectCode::Unsupported))
    }
}

fn mention(path: &str) -> String {
    format!("\n\n@{}", path.trim())
}

fn apply_config_option(meta: &mut SessionMeta, config_id: &str, value: &str) {
    // Prefer the option's own semantic category; fall back to its id so an
    // agent that ships no category still updates the right selector.
    let mut category = String::new();
    for option in &mut meta.config_options {
        if option.id() == Some(config_id) {
            option.current_value = Some(value.to_string());
            category = option.category().to_string();
            break;
        }
    }
    match category.as_str() {
        "model" | "model_config" => meta.selected_model = Some(value.to_string()),
        "thought_level" => meta.selected_effort = Some(value.to_string()),
        "mode" => meta.selected_mode = Some(value.to_string()),
        _ => match config_id {
            protocol::THOUGHT_LEVEL_CONFIG_ID => meta.selected_effort = Some(value.to_string()),
            "model" | "model_id" | "modelId" => meta.selected_model = Some(value.to_string()),
            _ => {}
        },
    }
}

/// Sync cached model and effort selectors from the latest `config_options`.
fn sync_selectors_from_config(meta: &mut SessionMeta) {
    if let Some(model) = protocol::model_config_option(&meta.config_options)
        .and_then(|option| option.current_value.clone())
    {
        meta.selected_model = Some(model);
    }
    if let Some(effort) = protocol::thought_level_config_option(&meta.config_options)
        .and_then(|option| option.current_value.clone())
    {
        meta.selected_effort = Some(effort);
    }
}

fn apply_load_result(meta: &mut SessionMeta, result: &LoadSessionResult) {
    if !result.models.is_empty() {
        meta.models = result
            .models
            .iter()
            .filter_map(decode_agent_model)
            .collect();
    }
    if !result.config_options.is_empty() {
        meta.config_options = result.config_options.clone();
        seed_selectors_from_config(meta);
    }
}

/// Seed the cached model, effort and mode selections from the session's
/// configuration options.
fn seed_selectors_from_config(meta: &mut SessionMeta) {
    if meta.selected_model.is_none() {
        meta.selected_model = protocol::model_config_option(&meta.config_options)
            .and_then(|option| option.current_value.clone());
    }
    if meta.selected_effort.is_none() {
        meta.selected_effort = protocol::thought_level_config_option(&meta.config_options)
            .and_then(|option| option.current_value.clone());
    }
}

fn decode_agent_model(value: &Value) -> Option<AgentModel> {
    let model: AgentModel = serde_json::from_value(value.clone()).ok()?;
    if model.model_id.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    Some(model)
}

fn effort_levels(options: &[ConfigOption]) -> Vec<String> {
    protocol::thought_level_config_option(options)
        .map(|option| {
            option
                .flatten_options()
                .into_iter()
                .filter_map(|value| value.value.clone().or_else(|| value.name.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn models_from_config(options: &[ConfigOption]) -> Vec<ModelOption> {
    protocol::model_config_option(options)
        .map(|option| {
            option
                .flatten_options()
                .into_iter()
                .filter_map(|value| {
                    let id = value.value.clone().or_else(|| value.name.clone())?;
                    Some(ModelOption {
                        label: value.name.clone().unwrap_or_else(|| id.clone()),
                        id,
                        efforts: Vec::new(),
                        default_effort: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Strip a Hub-qualified `{profile}/` prefix when present so the ACP agent
/// always receives its bare option/model id.
pub(crate) fn normalize_model_id<'a>(profile: &str, model: &'a str) -> &'a str {
    model
        .strip_prefix(profile)
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(model)
}

/// Derive a short fallback title from the first user prompt when the agent has
/// not pushed a `session_info_update` title yet.
fn fallback_session_title(prompt: &str) -> String {
    const MAX_CHARS: usize = 60;
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut chars = first_line.chars();
    let prefix: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Flush any accumulated live assistant blocks into history before a tool card
/// so live turn ordering matches `session/load` replay.
fn flush_live_assistant(
    meta: &mut SessionMeta,
    session_id: &str,
    history: &HistoryStore,
) -> Option<history::CommittedRow> {
    if meta.blocks.is_empty() {
        return None;
    }
    let flushed = std::mem::take(&mut meta.blocks);
    meta.block_offset = meta.block_offset.saturating_add(flushed.len());
    let blocks: Vec<HistoryBlock> = flushed
        .into_iter()
        .map(|block| match block.kind {
            LiveBlockKind::Text => HistoryBlock::Text { text: block.text },
            LiveBlockKind::Reasoning => HistoryBlock::Reasoning { text: block.text },
        })
        .collect();
    let text: String = blocks
        .iter()
        .filter_map(|block| match block {
            HistoryBlock::Text { text } | HistoryBlock::Reasoning { text } => Some(text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(history.append(
        session_id,
        HistoryMessage {
            message_id: String::new(),
            origin_attempt: meta.attempt.clone(),
            delivery_id: None,
            role: "assistant".into(),
            authored_at_unix_ms: now_unix_ms(),
            text,
            blocks,
        },
    ))
}

/// Resets turn state, notifies `session/cancel` when appropriate, and drains
/// pending approvals if `send()` was cancelled before committing.
async fn cleanup_cancelled_send(
    state: &Arc<State>,
    rpc: &Arc<RpcClient>,
    session_id: &str,
    attempt: &str,
    turn_seq: u64,
    notify_cancel: bool,
) {
    let owns_session = {
        let mut sessions = state.sessions.lock().await;
        match sessions.get_mut(session_id) {
            Some(meta) if meta.turn_seq == turn_seq => {
                if meta.attempt.as_deref() == Some(attempt) {
                    meta.reset_turn();
                }
                true
            }
            _ => false,
        }
    };
    if !owns_session {
        return;
    }
    state.history.set_running(session_id, false);
    if notify_cancel && rpc.is_alive() {
        let _ = rpc
            .notify(method::SESSION_CANCEL, protocol::cancel_params(session_id))
            .await;
    }
    let pending = state
        .approvals
        .drain_session(&NativeSessionId(session_id.to_string()));
    if !pending.is_empty() {
        for resolution in pending {
            let _ = rpc
                .respond(&resolution.upstream_id, resolution.outcome.to_wire())
                .await;
            let _ = state.events.send(SourceEvent::ApprovalResolved {
                native_id: resolution.native_id,
            });
        }
        let _ = state.activity.send(ActivityEvent::AttentionChanged {
            session: NativeSessionId(session_id.to_string()),
        });
    }
}

/// Resets turn state immediately if a `send()` future is cancelled before
/// committing `ready_tx`.
struct SendCancelGuard {
    state: Arc<State>,
    session_id: String,
    attempt: String,
    turn_seq: u64,
    armed: bool,
}

impl Drop for SendCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut sessions) = self.state.sessions.try_lock() {
            if let Some(meta) = sessions.get_mut(&self.session_id) {
                if meta.turn_seq == self.turn_seq
                    && meta.attempt.as_deref() == Some(self.attempt.as_str())
                {
                    meta.reset_turn();
                    self.state.history.set_running(&self.session_id, false);
                }
            }
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(&self.state);
            let session_id = self.session_id.clone();
            let attempt = self.attempt.clone();
            let turn_seq = self.turn_seq;
            handle.spawn(async move {
                let mut sessions = state.sessions.lock().await;
                if let Some(meta) = sessions.get_mut(&session_id) {
                    if meta.turn_seq == turn_seq
                        && meta.attempt.as_deref() == Some(attempt.as_str())
                    {
                        meta.reset_turn();
                        state.history.set_running(&session_id, false);
                    }
                }
            });
        }
    }
}

fn clear_loading_locked(
    sessions: &mut HashMap<String, SessionMeta>,
    session_id: &str,
    provisional: bool,
) {
    if provisional {
        let can_remove = sessions
            .get(session_id)
            .is_some_and(|meta| !meta.loaded && !meta.created_here && !meta.running);
        if can_remove {
            sessions.remove(session_id);
        }
    } else if let Some(meta) = sessions.get_mut(session_id) {
        meta.loading = false;
        meta.blocks.clear();
        meta.block_offset = 0;
        meta.tool_cards.clear();
        meta.replay_user_text = None;
        meta.replay_blocks.clear();
    }
}

/// Resets `meta.loading` and clears partial replay buffers if an
/// `ensure_session_loaded` future is cancelled mid-RPC.
struct LoadCancelGuard {
    state: Arc<State>,
    session_id: String,
    provisional: bool,
    armed: bool,
}

impl Drop for LoadCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.state.history.clear_session(&self.session_id);
        if let Ok(mut sessions) = self.state.sessions.try_lock() {
            clear_loading_locked(&mut sessions, &self.session_id, self.provisional);
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let state = Arc::clone(&self.state);
            let session_id = self.session_id.clone();
            let provisional = self.provisional;
            handle.spawn(async move {
                let mut sessions = state.sessions.lock().await;
                clear_loading_locked(&mut sessions, &session_id, provisional);
            });
        }
    }
}

fn tool_outcome(status: &str) -> ToolOutcome {
    match status.trim().to_ascii_lowercase().as_str() {
        "completed" | "succeeded" | "success" => ToolOutcome::Succeeded,
        "failed" | "error" => ToolOutcome::Failed,
        "cancelled" | "canceled" | "interrupted" => ToolOutcome::Interrupted,
        _ => ToolOutcome::Unspecified,
    }
}

fn push_result(activity: &mut ToolActivity, summary: String) {
    let summary = history::clamp_text(summary);
    if activity.summary.is_none() {
        activity.summary = Some(bound_summary(&summary));
    }
    activity.result.push(ToolResultPart::Text { text: summary });
}

fn bound_summary(summary: &str) -> String {
    history::clamp_text_to(summary.to_string(), TOOL_SUMMARY_BYTES)
}

fn tool_activity(
    call_id: &str,
    title: Option<&str>,
    kind: Option<&str>,
    status: Option<&str>,
    content: &[ToolCallContent],
    raw_input: Option<&Value>,
    locations: &[Value],
) -> ToolActivity {
    let name = title
        .filter(|title| !title.trim().is_empty())
        .or(kind)
        .map(str::to_string)
        .unwrap_or_else(|| "tool".into());
    let summary = content
        .iter()
        .filter_map(ToolCallContent::summary)
        .next()
        .or_else(|| raw_input.and_then(raw_input_summary))
        .or_else(|| location_summary(locations));
    ToolActivity {
        call_id: call_id.to_string(),
        name: history::clamp_text(name),
        summary: summary.map(|summary| bound_summary(&summary)),
        progress: None,
        // ACP reports a tool call before it runs, so preparation and execution
        // are the two stages the owner sees until the update settles it.
        stages: vec![ToolStage::Preparation, ToolStage::Execution],
        result: content
            .iter()
            .filter_map(ToolCallContent::summary)
            .map(|summary| ToolResultPart::Text {
                text: history::clamp_text(summary),
            })
            .collect(),
        outcome: status.map(tool_outcome).unwrap_or(ToolOutcome::Unspecified),
        failure_code: None,
        questions: Vec::new(),
    }
}

fn raw_input_summary(value: &Value) -> Option<String> {
    let object = value.as_object()?;
    for key in ["path", "command", "file_path", "query", "url", "name"] {
        if let Some(text) = object.get(key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return Some(bound_summary(text));
            }
        }
    }
    None
}

fn location_summary(locations: &[Value]) -> Option<String> {
    let path = locations.first()?.get("path")?.as_str()?.trim();
    (!path.is_empty()).then(|| bound_summary(path))
}

pub(crate) fn event_matches(
    event: &SourceEvent,
    session: &NativeSessionId,
    interests: Interests,
) -> bool {
    match event {
        SourceEvent::SessionUpserted(summary) => {
            summary.native_id == *session && interests.conversation
        }
        SourceEvent::SessionWithdrawn { native_id } => {
            native_id == session && interests.conversation
        }
        SourceEvent::HistoryBatch {
            session: target, ..
        }
        | SourceEvent::HistoryReset {
            session: target, ..
        }
        | SourceEvent::Live {
            session: target, ..
        }
        | SourceEvent::RunPhaseChanged {
            session: target, ..
        } => target == session && interests.conversation,
        SourceEvent::ApprovalRequested(request) => {
            request.session == *session && interests.approvals
        }
        SourceEvent::ApprovalResolved { .. } => interests.approvals,
        SourceEvent::QuestionRequested(request) => {
            request.session == *session && interests.questions
        }
        SourceEvent::QuestionResolved { .. } | SourceEvent::QuestionsChanged { .. } => {
            interests.questions
        }
        SourceEvent::QueueChanged {
            session: target, ..
        } => target == session,
        SourceEvent::Gap { scope, .. } => scope == &session.0,
    }
}

/// Feature advertisement shared by every ACP connection.
pub(crate) fn source_features() -> SourceFeatures {
    SourceFeatures {
        live_text: true,
        live_reasoning: true,
        tool_activity: true,
        conversation_notices: true,
        attachments: false,
        history_exact: true,
        questions_read: false,
        questions_answer_continued: false,
    }
}

/// Capability advertisement for one agent's declared capabilities.
pub(crate) fn capabilities_for(init: &InitializeResult) -> CapabilitySet {
    let capabilities: CapabilitySet = [
        OperationKind::ListSessions,
        OperationKind::CreateSession,
        OperationKind::ReadHistory,
        OperationKind::ReadState,
        OperationKind::Watch,
        OperationKind::Send,
        OperationKind::Interrupt,
        OperationKind::ListModels,
        OperationKind::ReadModel,
        OperationKind::SetModel,
        OperationKind::Approve,
    ]
    .into_iter()
    .collect();
    // `read_history` is advertised unconditionally: when the agent cannot
    // replay a persisted session the local window still answers it truthfully.
    let _ = init.agent_capabilities.load_session;
    capabilities
}
