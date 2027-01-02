//! Live Codex App Server connection and thread/turn/item mapping.

mod shared_history;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{stream, StreamExt, TryStreamExt};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::approval::{
    approval_guard, newcomer_approval_id, newcomer_question_batch_id, newcomer_question_id,
    question_guard, rejected, ApprovalRegistry, QuestionBatchEntry, QuestionCancelAction,
    QuestionRegistry, QuestionResolveAction, ResolveAction,
};
use crate::discovery::store_id_for;
use crate::identity::now_unix_ms;
use crate::protocol::{
    method, notification, AgentMessageDeltaParams, CommandApprovalParams, CommandExecutionStatus,
    ErrorNotificationParams, FileChangeApprovalParams, FileChangeEntry, InitializeResult,
    ItemNotificationParams, JsonId, McpToolCallStatus, ModelListResult, NativeItem, NativeThread,
    NativeTurn, ServerRequestResolvedParams, ThreadListResult, ThreadLoadedListResult,
    ThreadMutationResult, ThreadNameUpdatedParams, ThreadReadResult, ThreadStartedParams,
    ThreadStatusChangedParams, ToolUserInputParams, TurnNotificationParams, TurnStartResult,
    TurnSteerResult, TurnsListResult, UserInput,
};
use crate::rpc::{RpcClient, RpcFailure, ServerRequest};
use crate::types::{
    ApprovalRequest, CapabilitySet, Completeness, Decision, ExecutionOutcome, HistoryCursor,
    HistoryMessage, HistoryPage, InstanceIdentity, Interests, NativeCommand, NativeSessionId,
    NativeTurnId, QuestionAnswer, QuestionOption, QuestionRequest, Receipt, RejectCode,
    RuntimeState, ScopeProof, SessionPage, SessionSummary, SourceEvent, StoreKind, TurnInput,
};
use crate::WatchStream;
use crate::{AdapterError, ModelCatalog, ModelOption};

/// Fixed inventory cut. The Host reconciles membership only from a final page
/// for the same scope and generation.
pub(crate) const SESSION_PAGE_SIZE: u32 = 25;
pub(crate) const MODEL_PAGE_SIZE: u32 = 50;
const MAX_HISTORY_LIMIT: usize = 100;
const DEFAULT_HISTORY_LIMIT: usize = 50;
/// Messages in the baseline snapshot used to classify buffered live batches.
///
/// `codex-cli 0.130.0` (the pinned protocol surface in [`crate::protocol`])
/// exposes no monotonic sequence or epoch: item/turn notifications carry only
/// thread, turn and item ids, `ThreadItem.id` is an opaque string, and history
/// cursors are documented as opaque page tokens. A buffered [`SourceEvent`]
/// therefore cannot be ordered against the baseline cursor, so the only sound
/// classification is id membership in the baseline snapshot. The snapshot is one
/// bounded history page; this constant is that page's size.
///
/// Residual, deliberately not presented as a complete fix: a batch delayed past
/// a full page of newer committed messages is not covered by the snapshot and is
/// forwarded, which can replay an old message. The alternative (dropping
/// unclassified batches) could silently lose a live message, so the adapter
/// keeps the safe direction. Exact baseline truncation needs an ordering signal
/// on the wire; if a future pinned protocol exposes one, compare against it
/// instead of widening this window.
const BASELINE_SNAPSHOT_MESSAGES: usize = MAX_HISTORY_LIMIT;
const TOOL_START_CURSOR_PREFIX: &str = "tool-start:";
/// Byte budget for projected `commandExecution` output. It matches the other
/// 8 KiB tool-result projections (`fileChange`, MCP and dynamic tools): one
/// live history batch carries both the row fallback and the tool result, so a
/// multi-megabyte `aggregatedOutput` cannot be forwarded verbatim or the event
/// would exceed the relay frame bound and recycle the connection.
const MAX_COMMAND_OUTPUT_BYTES: usize = 8 * 1024;

pub(crate) struct ConnectionConfig {
    pub approval_ttl: Duration,
}

pub(crate) struct ScopeEvidence {
    pub store: StoreKind,
    pub store_id: String,
    pub codex_home: PathBuf,
}

struct ThreadMeta {
    summary: SessionSummary,
    indexed: bool,
    status: String,
    active_turn: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    /// Whether this connection has cached a native `thread/resume` (or the
    /// selection-bearing start/fork response) for the thread. `thread/list`
    /// summaries omit the model selection and prove only inventory membership,
    /// so a listed thread is not yet attestable for state/history selection.
    resumed: bool,
}

const MAX_ACTIVE_TURN_ITEMS: usize = 256;

struct State {
    threads: Mutex<HashMap<String, ThreadMeta>>,
    /// Threads created through this exact connection in a shared store.
    created: std::sync::RwLock<HashSet<String>>,
    seen_items: Mutex<HashSet<String>>,
    /// Completed items emitted during each thread's currently active turn so a
    /// watch joining mid-turn can replay them in order without missing the
    /// prompt or earlier tool rows.
    active_turn_items: Mutex<HashMap<String, Vec<SourceEvent>>>,
    approvals: ApprovalRegistry,
    questions: QuestionRegistry,
    events: broadcast::Sender<SourceEvent>,
    version: AtomicI64,
}

pub(crate) struct CodexConnection {
    identity: InstanceIdentity,
    capabilities: CapabilitySet,
    rpc: Arc<RpcClient>,
    state: Arc<State>,
    scope: ScopeEvidence,
    models: Mutex<Option<Vec<ModelOption>>>,
    config: ConnectionConfig,
    /// Child process this connection owns for a lazily started `stdio://`
    /// App Server. `spawn_stdio` sets `kill_on_drop(true)`, so dropping the
    /// connection reaps the process and no orphan or stale socket survives.
    _child: Option<tokio::process::Child>,
}

impl Drop for CodexConnection {
    fn drop(&mut self) {
        // Dropping a live source connection detaches. The worker tasks only
        // hold weak references, so this runs as soon as the Host releases it.
        self.rpc.close();
    }
}

impl CodexConnection {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        identity: InstanceIdentity,
        capabilities: CapabilitySet,
        rpc: Arc<RpcClient>,
        requests: mpsc::Receiver<ServerRequest>,
        scope: ScopeEvidence,
        config: ConnectionConfig,
        _init: InitializeResult,
        child: Option<tokio::process::Child>,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel::<SourceEvent>(512);
        let state = Arc::new(State {
            threads: Mutex::new(HashMap::new()),
            created: std::sync::RwLock::new(HashSet::new()),
            seen_items: Mutex::new(HashSet::new()),
            active_turn_items: Mutex::new(HashMap::new()),
            approvals: ApprovalRegistry::default(),
            questions: QuestionRegistry::default(),
            events,
            version: AtomicI64::new(1),
        });
        let connection = Arc::new(Self {
            identity,
            capabilities,
            rpc: Arc::clone(&rpc),
            state: Arc::clone(&state),
            scope,
            models: Mutex::new(None),
            config,
            _child: child,
        });

        let handler = Arc::downgrade(&connection);
        let mut notifications = rpc.subscribe();
        tokio::spawn(async move {
            Self::run_notifications(handler, &mut notifications).await;
        });
        let requests_handler = Arc::downgrade(&connection);
        tokio::spawn(async move {
            Self::run_requests(requests_handler, requests).await;
        });
        let cleanup = Arc::downgrade(&connection);
        let cleanup_rpc = Arc::clone(&rpc);
        tokio::spawn(async move {
            cleanup_rpc.wait_closed().await;
            if let Some(connection) = cleanup.upgrade() {
                connection.state.approvals.retire_all().await;
                connection.state.questions.retire_all().await;
            }
        });
        connection
    }

    fn next_version(&self) -> i64 {
        self.state.version.fetch_add(1, Ordering::SeqCst)
    }

    fn expires_at(&self) -> i64 {
        now_unix_ms().saturating_add(self.config.approval_ttl.as_millis() as i64)
    }

    async fn run_requests(connection: Weak<Self>, mut requests: mpsc::Receiver<ServerRequest>) {
        while let Some(request) = requests.recv().await {
            let Some(connection) = connection.upgrade() else {
                break;
            };
            match request.method.as_str() {
                crate::protocol::server_request::COMMAND_EXECUTION_APPROVAL => {
                    match serde_json::from_value::<CommandApprovalParams>(request.params) {
                        Ok(params) => connection.on_command_approval(request.id, params).await,
                        Err(error) => {
                            connection
                                .reject_server_request(request.id, error.to_string())
                                .await
                        }
                    }
                }
                crate::protocol::server_request::FILE_CHANGE_APPROVAL => {
                    match serde_json::from_value::<FileChangeApprovalParams>(request.params) {
                        Ok(params) => connection.on_file_change_approval(request.id, params).await,
                        Err(error) => {
                            connection
                                .reject_server_request(request.id, error.to_string())
                                .await
                        }
                    }
                }
                crate::protocol::server_request::TOOL_USER_INPUT => {
                    match serde_json::from_value::<ToolUserInputParams>(request.params) {
                        Ok(params) => connection.on_tool_user_input(request.id, params).await,
                        Err(error) => {
                            connection
                                .reject_server_request(request.id, error.to_string())
                                .await
                        }
                    }
                }
                other => {
                    // Only methods present in the pinned schema are answered;
                    // anything else is a protocol violation.
                    connection
                        .reject_server_request(
                            request.id,
                            format!("unsupported server request {other}"),
                        )
                        .await;
                }
            }
        }
    }

    async fn reject_server_request(&self, id: JsonId, detail: String) {
        let _ = self
            .rpc
            .respond_error(&id, -32601, &format!("unsupported: {detail}"))
            .await;
    }

    async fn on_command_approval(&self, id: JsonId, params: CommandApprovalParams) {
        let version = self.next_version();
        let native_id = newcomer_approval_id(
            "commandExecution",
            &params.thread_id,
            &params.turn_id,
            &params.item_id,
            &id,
            params.approval_id.as_deref(),
        );
        let mut request = ApprovalRequest {
            native_id,
            session: NativeSessionId(params.thread_id),
            turn: Some(NativeTurnId(params.turn_id)),
            tool_name: "commandExecution".into(),
            call_id: params.item_id,
            reason: params
                .reason
                .or(params.command)
                .or(params.cwd)
                .unwrap_or_default(),
            version,
            expires_at_unix_ms: self.expires_at(),
            native_guard: String::new(),
        };
        request.native_guard = approval_guard(&request);
        self.state.approvals.insert(request.clone(), id).await;
        self.publish(SourceEvent::ApprovalRequested(request));
    }

    async fn on_file_change_approval(&self, id: JsonId, params: FileChangeApprovalParams) {
        let version = self.next_version();
        let native_id = newcomer_approval_id(
            "fileChange",
            &params.thread_id,
            &params.turn_id,
            &params.item_id,
            &id,
            None,
        );
        let mut request = ApprovalRequest {
            native_id,
            session: NativeSessionId(params.thread_id),
            turn: Some(NativeTurnId(params.turn_id)),
            tool_name: "fileChange".into(),
            call_id: params.item_id,
            reason: params.reason.or(params.grant_root).unwrap_or_default(),
            version,
            expires_at_unix_ms: self.expires_at(),
            native_guard: String::new(),
        };
        request.native_guard = approval_guard(&request);
        self.state.approvals.insert(request.clone(), id).await;
        self.publish(SourceEvent::ApprovalRequested(request));
    }

    async fn on_tool_user_input(&self, id: JsonId, params: ToolUserInputParams) {
        if params.questions.is_empty() {
            let _ = self.rpc.respond(&id, json!({ "answers": {} })).await;
            return;
        }
        let expires_at = self.expires_at();
        let batch_version = self.next_version();
        let batch_id =
            newcomer_question_batch_id(&params.thread_id, &params.turn_id, &params.item_id, &id);
        let session = NativeSessionId(params.thread_id.clone());
        let mut entries = Vec::with_capacity(params.questions.len());
        let mut requests = Vec::with_capacity(params.questions.len());
        for question in params.questions {
            let version = self.next_version();
            let native_id = newcomer_question_id(
                &params.thread_id,
                &params.turn_id,
                &params.item_id,
                &id,
                &question.id,
            );
            let native_options = question.options.unwrap_or_default();
            let option_descriptions: Vec<(String, Option<String>)> = native_options
                .iter()
                .map(|option| {
                    let description =
                        (!option.description.is_empty()).then(|| option.description.clone());
                    (option.label.clone(), description)
                })
                .collect();
            let options: Vec<QuestionOption> = native_options
                .into_iter()
                .map(|option| QuestionOption {
                    id: option.label.clone(),
                    label: option.label,
                })
                .collect();
            let option_ids: Vec<String> = options.iter().map(|option| option.id.clone()).collect();
            let prompt = if question.header.is_empty() {
                question.question.clone()
            } else {
                format!("{}: {}", question.header, question.question)
            };
            let mut request = QuestionRequest {
                native_id,
                session: session.clone(),
                turn: Some(NativeTurnId(params.turn_id.clone())),
                prompt,
                options,
                allows_free_text: question.is_other,
                answers: Some(1),
                version,
                expires_at_unix_ms: expires_at,
                native_guard: String::new(),
            };
            request.native_guard = question_guard(&request);
            requests.push(request.clone());
            entries.push(QuestionBatchEntry {
                request,
                option_ids,
                question_key: question.id,
                header: question.header,
                question_text: question.question,
                option_descriptions,
            });
        }
        self.state
            .questions
            .insert_batch(
                batch_id,
                id,
                session,
                batch_version.max(0) as u64,
                expires_at,
                entries,
            )
            .await;
        for request in requests {
            self.publish(SourceEvent::QuestionRequested(request));
        }
    }

    fn publish(&self, event: SourceEvent) {
        let _ = self.state.events.send(event);
    }

    fn publish_notice(
        &self,
        thread_id: Option<&str>,
        category: crate::NoticeCategory,
        state: crate::NoticeState,
        summary: &str,
    ) {
        let Some(thread_id) = thread_id.filter(|thread| !thread.is_empty()) else {
            return;
        };
        let seq = self.next_version();
        self.publish(SourceEvent::HistoryBatch {
            session: NativeSessionId(thread_id.to_string()),
            from: None,
            messages: vec![HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: format!("notice-{seq}"),
                delivery_id: None,
                role: "notice".into(),
                blocks: vec![whalerein_hub::HistoryBlock::Notice(crate::NoticeContent {
                    category,
                    state,
                    summary: Some(summary.to_string()),
                })],
                text: String::new(),
            }],
            cursor: HistoryCursor(format!("notice:{seq}")),
        });
    }

    async fn run_notifications(
        connection: Weak<Self>,
        notifications: &mut broadcast::Receiver<crate::rpc::Notification>,
    ) {
        loop {
            match notifications.recv().await {
                Ok(notification) => {
                    let Some(connection) = connection.upgrade() else {
                        break;
                    };
                    connection.on_notification(notification).await;
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    let Some(connection) = connection.upgrade() else {
                        break;
                    };
                    connection.publish(SourceEvent::Gap {
                        scope: "codex".into(),
                        reason: format!("notification stream skipped {skipped} frames"),
                    });
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    async fn on_notification(&self, notification: crate::rpc::Notification) {
        match notification.method.as_str() {
            notification::THREAD_STARTED => {
                if let Ok(params) =
                    serde_json::from_value::<ThreadStartedParams>(notification.params)
                {
                    let summary = self.summarize(&params.thread).await;
                    self.cache_thread(&params.thread, summary.clone()).await;
                    self.publish(SourceEvent::SessionUpserted(summary));
                }
            }
            notification::THREAD_STATUS_CHANGED => {
                if let Ok(params) =
                    serde_json::from_value::<ThreadStatusChangedParams>(notification.params)
                {
                    let mut threads = self.state.threads.lock().await;
                    if let Some(meta) = threads.get_mut(&params.thread_id) {
                        let active = params.status.is_active();
                        meta.status = params.status.wire_name().to_string();
                        meta.summary.running = active;
                        if !active {
                            meta.active_turn = None;
                        }
                        let summary = meta.summary.clone();
                        drop(threads);
                        self.publish(SourceEvent::SessionUpserted(summary));
                    }
                }
            }
            notification::THREAD_NAME_UPDATED => {
                if let Ok(params) =
                    serde_json::from_value::<ThreadNameUpdatedParams>(notification.params)
                {
                    let mut threads = self.state.threads.lock().await;
                    if let Some(meta) = threads.get_mut(&params.thread_id) {
                        if let Some(name) = params.name {
                            meta.summary.title = truncate_title(&name);
                            let summary = meta.summary.clone();
                            drop(threads);
                            self.publish(SourceEvent::SessionUpserted(summary));
                        }
                    }
                }
            }
            notification::TURN_STARTED => {
                if let Ok(params) =
                    serde_json::from_value::<TurnNotificationParams>(notification.params)
                {
                    self.state
                        .active_turn_items
                        .lock()
                        .await
                        .remove(&params.thread_id);
                    self.cache_active_turn(&params.thread_id, &params.turn.id)
                        .await;
                    self.publish(SourceEvent::RunPhaseChanged {
                        session: NativeSessionId(params.thread_id.clone()),
                        running: true,
                    });
                    self.publish(SourceEvent::Live {
                        session: NativeSessionId(params.thread_id.clone()),
                        attempt: params.turn.id.clone(),
                        update: crate::LiveUpdate::Started { turn: 0, step: 0 },
                    });
                    self.publish_thread(&params.thread_id).await;
                }
            }
            notification::TURN_COMPLETED => {
                if let Ok(params) =
                    serde_json::from_value::<TurnNotificationParams>(notification.params)
                {
                    self.cache_active_turn(&params.thread_id, "").await;
                    self.publish(SourceEvent::Live {
                        session: NativeSessionId(params.thread_id.clone()),
                        attempt: params.turn.id.clone(),
                        update: crate::LiveUpdate::Ended {
                            committed: params.turn.status == "completed",
                            committed_seq: None,
                        },
                    });
                    self.emit_turn_items(&params.thread_id, &params.turn).await;
                    self.state
                        .active_turn_items
                        .lock()
                        .await
                        .remove(&params.thread_id);
                    self.publish(SourceEvent::RunPhaseChanged {
                        session: NativeSessionId(params.thread_id.clone()),
                        running: false,
                    });
                    self.publish_thread(&params.thread_id).await;
                }
            }
            notification::ITEM_STARTED => {
                if let Ok(params) =
                    serde_json::from_value::<ItemNotificationParams>(notification.params)
                {
                    self.cache_active_turn(&params.thread_id, &params.turn_id)
                        .await;
                    self.emit_tool_started(&params.thread_id, &params.item)
                        .await;
                }
            }
            notification::ITEM_COMPLETED => {
                if let Ok(params) =
                    serde_json::from_value::<ItemNotificationParams>(notification.params)
                {
                    self.emit_item(
                        &params.thread_id,
                        &params.item,
                        Some(params.turn_id.as_str()),
                    )
                    .await;
                }
            }
            notification::AGENT_MESSAGE_DELTA | notification::LEGACY_AGENT_MESSAGE_DELTA => {
                if let Ok(params) =
                    serde_json::from_value::<AgentMessageDeltaParams>(notification.params)
                {
                    if !params.thread_id.is_empty()
                        && !params.item_id.is_empty()
                        && !params.delta.is_empty()
                    {
                        self.publish(SourceEvent::Live {
                            session: NativeSessionId(params.thread_id.clone()),
                            attempt: params.turn_id.clone(),
                            update: crate::LiveUpdate::Delta {
                                block_id: params.item_id.clone(),
                                kind: crate::LiveBlockKind::Text,
                                text: params.delta.clone(),
                            },
                        });
                    }
                }
            }
            notification::SERVER_REQUEST_RESOLVED => {
                if let Ok(params) =
                    serde_json::from_value::<ServerRequestResolvedParams>(notification.params)
                {
                    if let Some(request_id) = params.request_id {
                        let thread = params.thread_id.as_deref();
                        let resolved_approvals = self
                            .state
                            .approvals
                            .native_resolved(&request_id, thread)
                            .await;
                        for native_id in resolved_approvals {
                            self.publish(SourceEvent::ApprovalResolved { native_id });
                        }
                        let resolved_questions = self
                            .state
                            .questions
                            .native_resolved(&request_id, thread)
                            .await;
                        for native_id in resolved_questions {
                            self.publish(SourceEvent::QuestionResolved { native_id });
                        }
                    }
                }
            }
            notification::ERROR => {
                let params = serde_json::from_value::<ErrorNotificationParams>(notification.params)
                    .unwrap_or_default();
                let thread = params
                    .thread_id
                    .as_deref()
                    .filter(|thread| !thread.is_empty());
                if params.will_retry {
                    // `willRetry: true` is a transient error that the native
                    // turn retries by itself. Committing a Failed/Omission
                    // notice here would leave a permanent "lost output" row
                    // inside a turn that later succeeds; the authoritative
                    // outcome still arrives through `turn/completed`.
                    return;
                }
                if let Some(thread) = thread {
                    let summary = error_notice_summary(params.detail());
                    self.publish_notice(
                        Some(thread),
                        crate::NoticeCategory::Omission,
                        crate::NoticeState::Failed,
                        &summary,
                    );
                } else {
                    self.publish(SourceEvent::Gap {
                        scope: "codex".into(),
                        reason: "native error".into(),
                    });
                }
            }
            notification::WARNING => {
                self.publish_notice(
                    notification.params.get("threadId").and_then(Value::as_str),
                    crate::NoticeCategory::Context,
                    crate::NoticeState::Completed,
                    "Codex warning",
                );
            }
            "__protocol/error" => {
                self.publish(SourceEvent::Gap {
                    scope: "codex".into(),
                    reason: notification
                        .params
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("protocol error")
                        .to_string(),
                });
            }
            _ => {}
        }
    }

    async fn cache_active_turn(&self, thread: &str, turn: &str) {
        let mut threads = self.state.threads.lock().await;
        if let Some(meta) = threads.get_mut(thread) {
            let active = !turn.is_empty();
            meta.active_turn = active.then(|| turn.to_string());
            meta.status = if active { "active" } else { "idle" }.to_string();
            meta.summary.running = active;
        }
    }

    async fn publish_thread(&self, thread: &str) {
        let threads = self.state.threads.lock().await;
        if let Some(meta) = threads.get(thread) {
            self.publish(SourceEvent::SessionUpserted(meta.summary.clone()));
        }
    }

    async fn emit_tool_started(&self, thread: &str, item: &NativeItem) {
        let Some((id, activity)) = tool_started_activity(item) else {
            return;
        };
        self.publish(SourceEvent::HistoryBatch {
            session: NativeSessionId(thread.to_string()),
            from: None,
            messages: vec![whalerein_hub::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: format!("tool-start-{id}"),
                delivery_id: None,
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(activity)],
                text: String::new(),
            }],
            cursor: HistoryCursor(format!("tool-start:{id}")),
        });
    }

    async fn emit_item(&self, thread: &str, item: &NativeItem, turn: Option<&str>) {
        let mut seen = self.state.seen_items.lock().await;
        let Some(id) = item.id() else {
            return;
        };
        if !seen.insert(id.to_string()) {
            return;
        }
        drop(seen);
        if let Some(mut message) = item_to_message(item) {
            // Only an agentMessage committed by `item/completed` belongs to the
            // exact live attempt that produced it. Plan and reasoning items are
            // assistant-role history rows but must not settle the streaming
            // agentMessage attempt; Core would drop subsequent deltas as stale.
            if matches!(item, NativeItem::AgentMessage { .. }) {
                message.origin_attempt = turn.filter(|turn| !turn.is_empty()).map(str::to_owned);
            }
            let cursor = shared_history::item_cursor(&message);
            let event = SourceEvent::HistoryBatch {
                session: NativeSessionId(thread.to_string()),
                from: None,
                messages: vec![message],
                cursor,
            };
            if turn.is_some_and(|turn| !turn.is_empty()) {
                let mut active = self.state.active_turn_items.lock().await;
                let items = active.entry(thread.to_string()).or_default();
                if items.len() < MAX_ACTIVE_TURN_ITEMS {
                    items.push(event.clone());
                }
            }
            self.publish(event);
        }
    }

    async fn emit_turn_items(&self, thread: &str, turn: &crate::protocol::NativeTurn) {
        for item in &turn.items {
            self.emit_item(thread, item, Some(turn.id.as_str())).await;
        }
    }

    async fn pending_confirmation(&self, session: &NativeSessionId) -> bool {
        let now = now_unix_ms();
        let pending = self.state.approvals.snapshot(Some(session)).await;
        if pending
            .iter()
            .any(|request| request.expires_at_unix_ms == 0 || request.expires_at_unix_ms > now)
        {
            return true;
        }
        let questions = self.state.questions.snapshot(Some(session)).await;
        questions
            .iter()
            .any(|request| request.expires_at_unix_ms == 0 || request.expires_at_unix_ms > now)
    }

    async fn summarize(&self, thread: &NativeThread) -> SessionSummary {
        // An isolated managed root proves instance membership. A shared store
        // proves store-level visibility only: exposing the wider store needs an
        // explicit owner choice, and a mutation needs a target this exact
        // connection created.
        let (proved, verified) = match &self.scope.store {
            StoreKind::Isolated => (true, true),
            StoreKind::Shared { .. } => {
                let created = self
                    .state
                    .created
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .contains(&thread.id);
                (false, created)
            }
        };
        let evidence = match &self.scope.store {
            StoreKind::Isolated => "managed App Server with an isolated data root".to_string(),
            StoreKind::Shared { .. } if verified => {
                "shared store; created on this runtime".to_string()
            }
            StoreKind::Shared { .. } => {
                let inside = thread
                    .path
                    .as_deref()
                    .map(|path| Path::new(path).starts_with(&self.scope.codex_home))
                    .unwrap_or(false);
                if inside {
                    "shared store; explicit owner consent required".to_string()
                } else {
                    "session rollout is outside the configured Codex home".to_string()
                }
            }
        };
        let needs_confirmation = self
            .pending_confirmation(&NativeSessionId(thread.id.clone()))
            .await;
        SessionSummary {
            native_id: NativeSessionId(thread.id.clone()),
            title: thread_title(thread),
            cwd: thread.cwd.clone(),
            updated_at_unix_ms: thread.updated_at.saturating_mul(1000),
            scope: ScopeProof {
                store_id: Some(self.scope.store_id.clone()),
                proved_membership: proved,
                evidence,
            },
            verified_target: verified,
            running: matches!(thread.status, crate::protocol::ThreadStatus::Active { .. }),
            queued_prompts: 0,
            archived: false,
            needs_confirmation,
        }
    }

    async fn cache_thread(&self, thread: &NativeThread, summary: SessionSummary) {
        let mut threads = self.state.threads.lock().await;
        let entry = threads
            .entry(thread.id.clone())
            .or_insert_with(|| ThreadMeta {
                summary: summary.clone(),
                indexed: false,
                status: thread.status.wire_name().to_string(),
                active_turn: None,
                model: None,
                effort: None,
                resumed: false,
            });
        entry.summary = summary;
        entry.status = thread.status.wire_name().to_string();
        if !matches!(thread.status, crate::protocol::ThreadStatus::Active { .. }) {
            // A list/resume/status read is authoritative evidence that the
            // thread is no longer running. A completion notification can be
            // missed, so retaining the old turn id here would reject every
            // later send as Busy even though the native thread is idle.
            entry.active_turn = None;
        }
    }

    async fn loaded_unindexed_sessions(&self) -> Result<Vec<SessionSummary>, AdapterError> {
        // A new thread is live before it appears in thread/list. Recover these
        // threads on a new Hub connection too, but never pull in other clients'
        // loaded threads from a shared Codex home.
        let owned = match &self.scope.store {
            StoreKind::Isolated => None,
            StoreKind::Shared { .. } => {
                let created = self
                    .state
                    .created
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if created.is_empty() {
                    return Ok(Vec::new());
                }
                Some(created.clone())
            }
        };
        let mut candidates = HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let mut params = json!({"limit": 100});
            if let Some(value) = &cursor {
                params["cursor"] = json!(value);
            }
            let value = self
                .rpc
                .request(method::THREAD_LOADED_LIST, params)
                .await
                .map_err(failure_to_error)?
                .map_err(rpc_reject_to_error)?;
            let page: ThreadLoadedListResult = serde_json::from_value(value)
                .map_err(|error| AdapterError::Protocol(error.to_string()))?;
            candidates.extend(
                page.data
                    .into_iter()
                    .filter(|id| owned.as_ref().is_none_or(|owned| owned.contains(id))),
            );
            let Some(next) = page.next_cursor else {
                let threads = self.state.threads.lock().await;
                candidates.retain(|id| !threads.get(id).is_some_and(|entry| entry.indexed));
                drop(threads);
                let results: Vec<_> = stream::iter(candidates)
                    .map(|id| self.read_loaded_summary(id))
                    .buffer_unordered(8)
                    .try_collect()
                    .await?;
                return Ok(results.into_iter().flatten().collect());
            };
            if cursor.as_ref() == Some(&next) {
                break;
            }
            cursor = Some(next);
        }
        Err(AdapterError::Protocol(
            "loaded thread inventory did not converge".into(),
        ))
    }

    async fn read_loaded_summary(
        &self,
        id: String,
    ) -> Result<Option<SessionSummary>, AdapterError> {
        let reply = self
            .rpc
            .request(
                method::THREAD_READ,
                json!({"threadId": id, "includeTurns": false}),
            )
            .await
            .map_err(failure_to_error)?;
        let value = match reply {
            Ok(value) => value,
            Err(error)
                if crate::protocol::reject_code_for(&error.message) == RejectCode::NotFound =>
            {
                // The thread may close between discovery and the read.
                return Ok(None);
            }
            Err(error) => return Err(rpc_reject_to_error(error)),
        };
        let read: ThreadReadResult = serde_json::from_value(value)
            .map_err(|error| AdapterError::Protocol(error.to_string()))?;
        if read.thread.id != id {
            return Err(AdapterError::Protocol(
                "loaded thread read returned another thread".into(),
            ));
        }
        let summary = self.summarize(&read.thread).await;
        self.cache_thread(&read.thread, summary.clone()).await;
        Ok(Some(summary))
    }

    async fn cache_selection(&self, thread: &str, model: Option<String>, effort: Option<String>) {
        let mut threads = self.state.threads.lock().await;
        if let Some(meta) = threads.get_mut(thread) {
            // An empty native selection is absence, not a model literally named
            // "". Otherwise `selected_model` would render the malformed
            // `codex/`.
            if let Some(model) = model.filter(|model| !model.is_empty()) {
                meta.model = Some(model);
            }
            if let Some(effort) = effort.filter(|effort| !effort.is_empty()) {
                meta.effort = Some(effort);
            }
            meta.resumed = true;
        }
    }

    /// Resume one thread and cache its selection-bearing response.
    ///
    /// `thread/list` summaries do not carry `model`/`reasoningEffort`, so a
    /// thread discovered through inventory is not attestable until this call
    /// succeeds. A thread with no persisted rollout yet (the server can still
    /// materialize it) is readable as empty: `Ok(None)`, not a missing thread.
    /// Any other not-found wording proves the id does not exist and returns a
    /// definite rejection, so callers never see a phantom idle session.
    async fn resume_thread(
        &self,
        thread: &str,
    ) -> Result<Option<ThreadMutationResult>, AdapterError> {
        let result = self
            .rpc
            .request(
                method::THREAD_RESUME,
                json!({"threadId": thread, "excludeTurns": true}),
            )
            .await
            .map_err(failure_to_error)?;
        match result {
            Ok(value) => {
                let resume: ThreadMutationResult = serde_json::from_value(value)
                    .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                let summary = self.summarize(&resume.thread).await;
                self.cache_thread(&resume.thread, summary).await;
                self.cache_selection(
                    thread,
                    Some(resume.model.clone()),
                    resume.reasoning_effort.clone(),
                )
                .await;
                Ok(Some(resume))
            }
            Err(error) => {
                let code = crate::protocol::reject_code_for(&error.message);
                if code != RejectCode::NotFound {
                    return Err(rpc_reject_to_error(error));
                }
                let detail = error.message.to_ascii_lowercase();
                if detail.contains("no rollout found") || detail.contains("materializ") {
                    Ok(None)
                } else {
                    Err(AdapterError::Rejected(RejectCode::NotFound))
                }
            }
        }
    }

    async fn ensure_thread(&self, thread: &str) -> Result<(), AdapterError> {
        if self
            .state
            .threads
            .lock()
            .await
            .get(thread)
            .is_some_and(|meta| meta.resumed)
        {
            return Ok(());
        }
        self.resume_thread(thread).await.map(|_| ())
    }

    /// Read one history window without resuming the thread.
    ///
    /// `max_bytes` is the caller's response byte budget (`0` = unbounded).
    /// Backward pages keep the newest rows that fit the documented 4/5 budget
    /// and stop before the next older row, returning a `codex-before:` cursor
    /// as the continuation so every trimmed row stays reachable. Forward and
    /// repair reads stay unbudgeted.
    async fn read_history_window(
        &self,
        session: &NativeSessionId,
        cursor: Option<HistoryCursor>,
        cut: Option<HistoryCursor>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<HistoryPage, AdapterError> {
        // Reading inventory history never resumes the thread: `thread/resume`
        // loads (and advertises) the thread as this client's own writer, which
        // would race a Codex Desktop or CLI session over the same profile.
        // `thread/turns/list` reads persisted turns without taking it over.
        let limit = if limit == 0 {
            DEFAULT_HISTORY_LIMIT
        } else {
            limit
        }
        .clamp(1, MAX_HISTORY_LIMIT);
        let mut window = shared_history::Window::try_new(cursor.as_ref(), cut, limit, max_bytes)?;
        if window.is_empty_cut() {
            window.mark_empty_cut();
        } else {
            self.scan_read_write(session, |message| window.push(message))
                .await?;
        }
        window
            .finish()
            .ok_or_else(|| AdapterError::Protocol("Codex history position no longer exists".into()))
    }

    /// Pin the watch baseline and collect the message ids that snapshot covers.
    ///
    /// The event receiver is subscribed before the baseline snapshot so live
    /// items committed while the snapshot is taken are not lost. That also
    /// queues events whose items the snapshot already contains; reading a
    /// bounded history page when events are waiting lets the watch drop replay
    /// batches that name an item proven to be inside the snapshot instead of
    /// emitting cursors behind the baseline.
    ///
    /// See [`BASELINE_SNAPSHOT_MESSAGES`] for why this is snapshot membership
    /// rather than a position comparison, and for the documented residual that
    /// comes with it.
    async fn watch_baseline(
        &self,
        session: &NativeSessionId,
        receiver: &broadcast::Receiver<SourceEvent>,
    ) -> Result<(HistoryCursor, HashSet<String>), AdapterError> {
        // A missing thread is a definite not-found (the request/scan classifies
        // it); it must not become an empty watch over a phantom session.
        let page =
            whalerein_hub::AgentConnection::read_history_at(self, session, None, None, 1).await?;
        let mut baseline = page
            .head_cursor
            .unwrap_or_else(shared_history::empty_cursor);
        let mut baseline_ids: HashSet<String> = page
            .messages
            .into_iter()
            .map(|message| message.message_id)
            .collect();
        if receiver.is_empty() {
            return Ok((baseline, baseline_ids));
        }
        let tail = whalerein_hub::AgentConnection::read_history_at(
            self,
            session,
            None,
            None,
            BASELINE_SNAPSHOT_MESSAGES,
        )
        .await?;
        baseline = tail
            .head_cursor
            .unwrap_or_else(shared_history::empty_cursor);
        baseline_ids = tail
            .messages
            .into_iter()
            .map(|message| message.message_id)
            .collect();
        Ok((baseline, baseline_ids))
    }

    async fn catalog(&self) -> Result<Vec<ModelOption>, AdapterError> {
        if let Some(models) = self.models.lock().await.as_ref() {
            return Ok(models.clone());
        }
        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let mut params = json!({"limit": MODEL_PAGE_SIZE});
            if let Some(cursor) = &cursor {
                params["cursor"] = json!(cursor);
            }
            let result = self
                .rpc
                .request(method::MODEL_LIST, params)
                .await
                .map_err(failure_to_error)?;
            let value = result.map_err(rpc_reject_to_error)?;
            let page: ModelListResult = serde_json::from_value(value)
                .map_err(|error| AdapterError::Protocol(error.to_string()))?;
            for model in page.data {
                models.push(ModelOption {
                    id: model.id,
                    label: model.display_name,
                    efforts: model
                        .supported_reasoning_efforts
                        .into_iter()
                        .map(|effort| effort.reasoning_effort)
                        .collect(),
                    default_effort: Some(model.default_reasoning_effort),
                });
            }
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        *self.models.lock().await = Some(models.clone());
        Ok(models)
    }

    async fn write_resolution(&self, action: ResolveAction) -> ExecutionOutcome {
        let ResolveAction::Write {
            json_id,
            result,
            receipt,
        } = action;
        match self.rpc.respond(&json_id, result).await {
            Ok(()) => ExecutionOutcome::Confirmed(Receipt::new(receipt)),
            Err(failure) => ExecutionOutcome::Unknown {
                detail: format!("native response was not written: {}", failure.detail),
            },
        }
    }
}

#[async_trait]
impl crate::AgentConnection for CodexConnection {
    fn identity(&self) -> &InstanceIdentity {
        &self.identity
    }

    fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    fn is_closed(&self) -> bool {
        !self.rpc.is_alive()
    }

    async fn list_sessions(&self, cursor: Option<String>) -> Result<SessionPage, AdapterError> {
        let mut params = json!({"limit": SESSION_PAGE_SIZE});
        if let Some(cursor) = &cursor {
            params["cursor"] = json!(cursor);
        }
        let result = self
            .rpc
            .request(method::THREAD_LIST, params)
            .await
            .map_err(failure_to_error)?;
        let value = result.map_err(rpc_reject_to_error)?;
        let page: ThreadListResult = serde_json::from_value(value)
            .map_err(|error| AdapterError::Protocol(error.to_string()))?;
        let mut sessions = Vec::with_capacity(page.data.len());
        for thread in &page.data {
            let summary = self.summarize(thread).await;
            self.cache_thread(thread, summary.clone()).await;
            sessions.push(summary);
        }
        {
            let mut threads = self.state.threads.lock().await;
            for thread in &page.data {
                if let Some(meta) = threads.get_mut(&thread.id) {
                    meta.indexed = true;
                }
            }
        }
        let completeness = if page.next_cursor.is_some() {
            Completeness::Partial
        } else {
            sessions.extend(self.loaded_unindexed_sessions().await?);
            Completeness::Complete
        };
        Ok(SessionPage {
            sessions,
            next_cursor: page.next_cursor,
            completeness,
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
        self.read_history_window(session, cursor, cut, limit, 0)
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
        self.read_history_window(session, cursor, cut, limit, max_bytes)
            .await
    }

    async fn read_state(&self, session: &NativeSessionId) -> Result<RuntimeState, AdapterError> {
        self.ensure_thread(&session.0).await?;
        let threads = self.state.threads.lock().await;
        let meta = threads.get(&session.0);
        Ok(RuntimeState {
            session: session.clone(),
            phase: meta
                .map(|meta| meta.status.clone())
                .unwrap_or_else(|| "idle".into()),
            turn: meta
                .and_then(|meta| meta.active_turn.clone())
                .map(NativeTurnId),
            selected_model: meta
                .and_then(|meta| meta.model.as_ref())
                .map(|model| format!("{}/{model}", crate::PRODUCT_KEY)),
            selected_effort: meta.and_then(|meta| meta.effort.clone()),
            model_read: None,
        })
    }

    async fn read_wait_state(
        &self,
        session: &NativeSessionId,
    ) -> Result<crate::WaitState, AdapterError> {
        if !self.rpc.is_alive() {
            return Err(AdapterError::Transport("connection is closed".into()));
        }
        // Passive activity/baseline reads must never call `thread/resume`,
        // which loads an idle thread into the child process and can race
        // Codex Desktop/CLI over the same profile. Prefer cached state and
        // fall back to read-only `thread/read(includeTurns: false)`.
        let cached = self
            .state
            .threads
            .lock()
            .await
            .get(&session.0)
            .map(|meta| meta.summary.running || meta.active_turn.is_some());
        let running = match cached {
            Some(running) => running,
            None => match self.read_loaded_summary(session.0.clone()).await? {
                Some(summary) => summary.running,
                None => return Err(AdapterError::Rejected(RejectCode::NotFound)),
            },
        };
        let now = now_unix_ms();
        let mut pending_input = Vec::new();
        if self
            .state
            .approvals
            .snapshot(Some(session))
            .await
            .into_iter()
            .any(|item| item.expires_at_unix_ms == 0 || item.expires_at_unix_ms > now)
        {
            pending_input.push(crate::WaitInput::Approval);
        }
        if self
            .state
            .questions
            .snapshot(Some(session))
            .await
            .into_iter()
            .any(|item| item.expires_at_unix_ms == 0 || item.expires_at_unix_ms > now)
        {
            pending_input.push(crate::WaitInput::Question);
        }
        Ok(crate::WaitState {
            active: true,
            running,
            queue_available: false,
            pending_input,
        })
    }

    async fn watch(
        &self,
        session: &NativeSessionId,
        interests: Interests,
    ) -> Result<WatchStream, AdapterError> {
        if !self
            .capabilities
            .contains(&crate::types::OperationKind::Watch)
        {
            return Err(AdapterError::Unsupported);
        }
        let mut receiver = self.state.events.subscribe();
        // Load the thread for live notifications (a listed thread may be
        // unloaded) and cache the selection it reports. A failed resume must
        // fail the watch: opening a baseline-only stream for an unloaded thread
        // would never deliver live notifications. A genuinely unmaterialized
        // thread still returns Ok(None) and keeps its empty baseline.
        self.resume_thread(&session.0).await?;
        let (baseline, baseline_ids) = self.watch_baseline(session, &receiver).await?;
        let pending_turn_items = if interests.conversation {
            self.state
                .active_turn_items
                .lock()
                .await
                .get(&session.0)
                .cloned()
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut cursor = baseline.clone();
        let mut delivered_ids = baseline_ids;
        let (sender, events) = mpsc::channel(256);
        let session = session.clone();
        let rpc = Arc::clone(&self.rpc);
        tokio::spawn(async move {
            // Replay completed items already emitted in the active turn before
            // this watch subscribed, keeping cursor chaining and id dedupe.
            for mut event in pending_turn_items {
                if let SourceEvent::HistoryBatch {
                    from,
                    cursor: ref next,
                    ref messages,
                    ..
                } = &mut event
                {
                    if *next == cursor || history_batch_in_baseline(next, &delivered_ids) {
                        continue;
                    }
                    *from = Some(cursor.clone());
                    cursor = next.clone();
                    for message in messages {
                        delivered_ids.insert(message.message_id.clone());
                    }
                }
                if sender.send(event).await.is_err() {
                    return;
                }
            }
            loop {
                let event = tokio::select! {
                    event = receiver.recv() => event,
                    _ = sender.closed() => break,
                    // The broadcast channel belongs to this connection, not
                    // the RPC. Close the watch when the native App Server
                    // exits so a held adapter Arc cannot keep the Hub's watch
                    // and permit alive on a dead source.
                    _ = rpc.wait_closed() => break,
                };
                match event {
                    Ok(mut event) => {
                        if !event_matches(&event, &session) || !interest_matches(&event, &interests)
                        {
                            continue;
                        }
                        if let SourceEvent::HistoryBatch {
                            from,
                            cursor: ref next,
                            ref messages,
                            ..
                        } = &mut event
                        {
                            // Drop the duplicate of the batch that is already
                            // current (`next == cursor`) and batches whose item
                            // the baseline snapshot or active-turn replay already
                            // delivered.
                            if *next == cursor || history_batch_in_baseline(next, &delivered_ids) {
                                continue;
                            }
                            *from = Some(cursor.clone());
                            cursor = next.clone();
                            for message in messages {
                                delivered_ids.insert(message.message_id.clone());
                            }
                        }
                        if sender.send(event).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let gap = SourceEvent::Gap {
                            scope: session.0.clone(),
                            reason: format!("watch skipped {skipped} events"),
                        };
                        if sender.send(gap).await.is_err() {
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

    async fn watch_activity(
        &self,
    ) -> Result<mpsc::Receiver<whalerein_hub::ActivityEvent>, AdapterError> {
        if !self
            .capabilities
            .contains(&crate::types::OperationKind::Watch)
        {
            return Err(AdapterError::Unsupported);
        }
        if !self.rpc.is_alive() {
            return Err(AdapterError::Transport("connection is closed".into()));
        }
        // Provide an O(1) connection-wide activity stream backed by this
        // connection's notification/request broadcast. Resuming every
        // historical thread via per-session watches would load the entire
        // Codex profile into memory, spike CPU, and still cannot observe
        // threads running in Codex Desktop/CLI.
        let mut receiver = self.state.events.subscribe();
        let (sender, events) = mpsc::channel(256);
        let rpc = Arc::clone(&self.rpc);
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    event = receiver.recv() => event,
                    _ = sender.closed() => break,
                    _ = rpc.wait_closed() => break,
                };
                match event {
                    Ok(event) => {
                        let Some(activity) = source_event_to_activity(event) else {
                            continue;
                        };
                        if sender.send(activity).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let gap = whalerein_hub::ActivityEvent::Gap {
                            reason: format!("activity stream skipped {skipped} events"),
                        };
                        if sender.send(gap).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        Ok(events)
    }

    async fn create_session(
        &self,
        request: whalerein_hub::CreateRequest,
    ) -> Result<whalerein_hub::CreatedSession, AdapterError> {
        if request.preferred_session.is_some() {
            return Err(AdapterError::Unsupported);
        }
        // CODEX-R3: the pinned schema can place a new thread at `cwd` but has
        // no workspace concept. A non-empty client `workspace` is rejected
        // explicitly instead of being silently dropped.
        if request
            .workspace
            .as_deref()
            .is_some_and(|workspace| !workspace.trim().is_empty())
        {
            return Err(AdapterError::Rejected(RejectCode::Unsupported));
        }
        let mut params = json!({});
        if let Some(cwd) = request.cwd {
            params["cwd"] = json!(cwd);
        }
        if let Some(preset) = request.preset {
            params["config"] = json!({ "preset": preset });
        }
        let result = self
            .rpc
            .request(method::THREAD_START, params)
            .await
            .map_err(|failure| {
                if failure.kind == crate::rpc::FailureKind::NotSent {
                    // The frame never entered the transport: no thread can have
                    // been created, so the create is a definite failure.
                    AdapterError::Rejected(RejectCode::Internal)
                } else {
                    failure_to_error(failure)
                }
            })?;
        match result {
            Ok(value) => {
                let start: ThreadMutationResult = serde_json::from_value(value)
                    .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                if start.thread.id.is_empty() {
                    return Err(AdapterError::Protocol(
                        "thread/start returned no thread id".into(),
                    ));
                }
                self.state
                    .created
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(start.thread.id.clone());
                let summary = self.summarize(&start.thread).await;
                let title = summary.title.clone();
                self.cache_thread(&start.thread, summary).await;
                self.cache_selection(&start.thread.id, Some(start.model), start.reasoning_effort)
                    .await;
                Ok(whalerein_hub::CreatedSession {
                    native_id: NativeSessionId(start.thread.id),
                    title,
                    warning: None,
                })
            }
            Err(error) => {
                // A native JSON-RPC rejection of `thread/start` is a definite
                // failure, exactly like the other Codex mutations (`execute`
                // maps them through `reject_code_for`). Wrapping it as a
                // protocol error would make the Hub journal an uncertain
                // outcome that "may have created" a thread. Wording that
                // proves no rejection class stays uncertain instead.
                if error.is_oversized_reply() {
                    // The native reply arrived, so the thread may exist even
                    // though its oversized body could not be decoded.
                    return Err(AdapterError::Protocol(format!(
                        "thread/start was dispatched but its reply exceeded the frame limit; the native thread may have been created: {}",
                        error.message
                    )));
                }
                let code = crate::protocol::reject_code_for(&error.message);
                if code == RejectCode::Internal {
                    Err(AdapterError::Protocol(error.message))
                } else {
                    Err(AdapterError::Rejected(code))
                }
            }
        }
    }

    async fn models(&self, _session: &NativeSessionId) -> Result<ModelCatalog, AdapterError> {
        Ok(ModelCatalog {
            groups: vec![whalerein_hub::ModelGroup {
                id: crate::PRODUCT_KEY.into(),
                name: "Codex".into(),
                models: self.catalog().await?,
            }],
            ..Default::default()
        })
    }

    async fn queue(
        &self,
        _session: &NativeSessionId,
    ) -> Result<whalerein_hub::QueueSnapshot, AdapterError> {
        Err(AdapterError::Unsupported)
    }

    async fn approvals(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<ApprovalRequest>, AdapterError> {
        Ok(self.state.approvals.snapshot(session).await)
    }

    async fn questions(
        &self,
        session: Option<&NativeSessionId>,
    ) -> Result<Vec<QuestionRequest>, AdapterError> {
        Ok(self.state.questions.snapshot(session).await)
    }

    fn supports_question_batches(&self) -> bool {
        true
    }

    async fn question_batches(
        &self,
        session: &NativeSessionId,
    ) -> Result<whalerein_hub::question::NativeQuestionInventory, AdapterError> {
        Ok(self
            .state
            .questions
            .batches_snapshot(session, &self.identity.incarnation, now_unix_ms())
            .await)
    }

    async fn answer_question_batch(
        &self,
        batch: &whalerein_hub::question::NativeQuestionBatch,
        answers: &[whalerein_hub::question::BatchAnswerItem],
        _cancel: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<ExecutionOutcome, AdapterError> {
        match self
            .state
            .questions
            .answer_batch(batch, answers, now_unix_ms())
            .await
        {
            Ok(QuestionResolveAction::Write {
                json_id,
                result,
                receipt,
                batch_id,
                member_ids,
            }) => {
                let outcome = self
                    .write_resolution(ResolveAction::Write {
                        json_id,
                        result,
                        receipt,
                    })
                    .await;
                let written = matches!(outcome, ExecutionOutcome::Confirmed(_));
                self.state.questions.finish_batch(&batch_id, written).await;
                if written {
                    // The native `serverRequest/resolved` notification arrives
                    // after the batch left the pending registry and settles
                    // nothing, so a confirmed answer must announce every
                    // member itself (like `cancel_question_batch`). The
                    // registry's pending/settling fences make native and
                    // adapter publication mutually exclusive.
                    for native_id in member_ids {
                        self.publish(SourceEvent::QuestionResolved { native_id });
                    }
                }
                Ok(outcome)
            }
            Ok(QuestionResolveAction::Deferred { receipt }) => {
                Ok(ExecutionOutcome::Confirmed(Receipt::new(receipt)))
            }
            Err(outcome) => Ok(outcome),
        }
    }

    async fn cancel_question_batch(
        &self,
        batch: &whalerein_hub::question::NativeQuestionBatch,
    ) -> Result<ExecutionOutcome, AdapterError> {
        match self
            .state
            .questions
            .cancel_batch(batch, now_unix_ms())
            .await
        {
            Ok(QuestionCancelAction::WriteError {
                json_id,
                receipt,
                batch_id,
                member_ids,
            }) => {
                let outcome = match self
                    .rpc
                    .respond_error(&json_id, -32000, "question cancelled by user")
                    .await
                {
                    Ok(()) => ExecutionOutcome::Confirmed(Receipt::new(receipt)),
                    Err(failure) => ExecutionOutcome::Unknown {
                        detail: format!("native cancellation was not written: {}", failure.detail),
                    },
                };
                let written = matches!(outcome, ExecutionOutcome::Confirmed(_));
                self.state.questions.finish_batch(&batch_id, written).await;
                if written {
                    for native_id in member_ids {
                        self.publish(SourceEvent::QuestionResolved { native_id });
                    }
                }
                Ok(outcome)
            }
            Err(outcome) => Ok(outcome),
        }
    }

    async fn execute(&self, command: NativeCommand) -> Result<ExecutionOutcome, AdapterError> {
        match command {
            NativeCommand::Send {
                request_id,
                session,
                input,
            } => {
                let (method_name, params) = match &input {
                    TurnInput::Text(text) => (
                        method::TURN_START,
                        json!({
                            "threadId": session.0,
                            "input": [{"type": "text", "text": text}],
                        }),
                    ),
                    TurnInput::Deliver {
                        mode: whalerein_hub::DeliveryMode::Steer,
                        ..
                    } => {
                        return Ok(rejected(
                            RejectCode::Unsupported,
                            "steering requires a native turn target",
                        ));
                    }
                    TurnInput::WithImages { text, images }
                    | TurnInput::Deliver { text, images, .. } => {
                        use base64::Engine as _;
                        let mut input = vec![serde_json::json!({"type": "text", "text": text})];
                        for image in images {
                            input.push(serde_json::json!({
                                "type": "image",
                                "url": format!(
                                    "data:{};base64,{}",
                                    image.media_type,
                                    base64::engine::general_purpose::STANDARD.encode(&image.data)
                                ),
                            }));
                        }
                        (
                            method::TURN_START,
                            json!({"threadId": session.0, "input": input}),
                        )
                    }
                    TurnInput::Content {
                        text,
                        images,
                        files,
                        remote_refs,
                        mode,
                    } => {
                        // The pinned 0.130.0 `UserInput` union has no file-bytes
                        // or generic path-reference part. The Hub staged-file
                        // and remote-ref parts are forwarded only through a
                        // native shape this adapter can prove; there is none,
                        // so the whole submission is a definite rejection
                        // instead of a silent drop.
                        if !files.is_empty() {
                            return Ok(rejected(
                                RejectCode::Unsupported,
                                "Codex App Server has no native staged-file input; the submission was not sent",
                            ));
                        }
                        if !remote_refs.is_empty() {
                            return Ok(rejected(
                                RejectCode::Unsupported,
                                "Codex App Server has no native remote-path input; the submission was not sent",
                            ));
                        }
                        if *mode == whalerein_hub::DeliveryMode::Steer {
                            return Ok(rejected(
                                RejectCode::Unsupported,
                                "steering requires a native turn target",
                            ));
                        }
                        use base64::Engine as _;
                        let mut input = vec![serde_json::json!({"type": "text", "text": text})];
                        for image in images {
                            input.push(serde_json::json!({
                                "type": "image",
                                "url": format!(
                                    "data:{};base64,{}",
                                    image.media_type,
                                    base64::engine::general_purpose::STANDARD.encode(&image.data)
                                ),
                            }));
                        }
                        (
                            method::TURN_START,
                            json!({"threadId": session.0, "input": input}),
                        )
                    }
                    TurnInput::Steer { turn, text } => (
                        method::TURN_STEER,
                        json!({
                            "threadId": session.0,
                            "expectedTurnId": turn.0,
                            "input": [{"type": "text", "text": text}],
                        }),
                    ),
                };
                // A stdio App Server starts fresh, so a session discovered by
                // inventory is not loaded yet. Writes resume it on demand;
                // reads never do. A missing thread is a definite pre-dispatch
                // rejection rather than an uncertain native outcome.
                if let Some(outcome) = self.prepare_write(&session.0).await? {
                    return Ok(outcome);
                }
                if method_name == method::TURN_START && self.turn_is_active(&session.0).await {
                    return Ok(rejected(
                        RejectCode::Busy,
                        "this session already has an active turn; wait for it to finish or start a new session",
                    ));
                }
                let result = self.rpc.request(method_name, params).await;
                let result = match result {
                    Ok(result) => result,
                    Err(failure) => {
                        return Ok(mutation_failure(
                            failure,
                            format!(
                                "transport failed after {method_name} was dispatched; request {request_id} must not be resent"
                            ),
                        ))
                    }
                };
                match result {
                    Ok(value) => {
                        if method_name == method::TURN_START {
                            let response: TurnStartResult = serde_json::from_value(value)
                                .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                            Ok(ExecutionOutcome::Confirmed(Receipt::new(response.turn.id)))
                        } else {
                            let response: TurnSteerResult = serde_json::from_value(value)
                                .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                            Ok(ExecutionOutcome::Confirmed(Receipt::new(response.turn_id)))
                        }
                    }
                    Err(error) => Ok(mutation_rpc_error(
                        error,
                        format!(
                            "{method_name} was dispatched but its reply exceeded the frame limit; request {request_id} must not be resent"
                        ),
                    )),
                }
            }
            NativeCommand::Interrupt { session, turn } => {
                if let Some(outcome) = self.prepare_write(&session.0).await? {
                    return Ok(outcome);
                }
                let turn = match turn {
                    Some(turn) => Some(turn),
                    None => {
                        let cached = self
                            .state
                            .threads
                            .lock()
                            .await
                            .get(&session.0)
                            .and_then(|meta| meta.active_turn.clone())
                            .map(NativeTurnId);
                        match cached {
                            Some(turn) => Some(turn),
                            None => {
                                // Resolving the active turn is a read before the
                                // interrupt is dispatched; a failure here proves
                                // no interrupt was sent.
                                let resolved = match self.resolve_active_turn(&session).await {
                                    Ok(resolved) => resolved,
                                    Err(AdapterError::Unsupported) => {
                                        return Ok(rejected(
                                            RejectCode::Unsupported,
                                            "active turn resolution is unsupported",
                                        ))
                                    }
                                    Err(error) => {
                                        return Ok(rejected(
                                            RejectCode::Internal,
                                            format!(
                                                "could not resolve the active turn before interrupt dispatch: {error}"
                                            ),
                                        ))
                                    }
                                };
                                if let Some(turn) = &resolved {
                                    self.cache_active_turn(&session.0, &turn.0).await;
                                }
                                resolved
                            }
                        }
                    }
                };
                let Some(turn) = turn else {
                    return Ok(rejected(
                        RejectCode::InvalidRequest,
                        "interrupt requires the exact native turn id",
                    ));
                };
                let result = self
                    .rpc
                    .request(
                        method::TURN_INTERRUPT,
                        json!({"threadId": session.0, "turnId": turn.0}),
                    )
                    .await;
                let result = match result {
                    Ok(result) => result,
                    Err(failure) => {
                        return Ok(mutation_failure(
                            failure,
                            "transport failed after turn/interrupt was dispatched",
                        ))
                    }
                };
                match result {
                    Ok(_) => Ok(ExecutionOutcome::Confirmed(Receipt::new(turn.0))),
                    Err(error) => Ok(mutation_rpc_error(
                        error,
                        "turn/interrupt was dispatched but its reply exceeded the frame limit; the interrupt may have executed",
                    )),
                }
            }
            NativeCommand::Fork { session, from_turn } => {
                // The pinned schema cannot represent a "from turn" boundary.
                // Reject it before dispatch to avoid silently forking at the head.
                if from_turn.is_some() {
                    return Ok(rejected(
                        RejectCode::Unsupported,
                        "app-server 0.130.0 forks at the persisted head only",
                    ));
                }
                if let Some(outcome) = self.prepare_write(&session.0).await? {
                    return Ok(outcome);
                }
                let params = json!({"threadId": session.0, "excludeTurns": false});
                let result = self.rpc.request(method::THREAD_FORK, params).await;
                let result = match result {
                    Ok(result) => result,
                    Err(failure) => {
                        return Ok(mutation_failure(
                            failure,
                            "transport failed after thread/fork was dispatched",
                        ))
                    }
                };
                match result {
                    Ok(value) => {
                        let response: ThreadMutationResult = serde_json::from_value(value)
                            .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                        if response.thread.id == session.0 {
                            return Ok(rejected(
                                RejectCode::Internal,
                                "thread/fork returned the parent identity",
                            ));
                        }
                        self.state
                            .created
                            .write()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(response.thread.id.clone());
                        let summary = self.summarize(&response.thread).await;
                        self.cache_thread(&response.thread, summary.clone()).await;
                        self.cache_selection(
                            &response.thread.id,
                            Some(response.model),
                            response.reasoning_effort,
                        )
                        .await;
                        self.publish(SourceEvent::SessionUpserted(summary));
                        Ok(ExecutionOutcome::Confirmed(Receipt::new(
                            response.thread.id,
                        )))
                    }
                    Err(error) => Ok(mutation_rpc_error(
                        error,
                        "thread/fork was dispatched but its reply exceeded the frame limit; the native fork may have created a thread",
                    )),
                }
            }
            NativeCommand::SetModel {
                session,
                model,
                effort,
            } => {
                if effort.is_some() {
                    return Ok(rejected(
                        RejectCode::Unsupported,
                        "app-server 0.130.0 exposes reasoning effort only as a turn/start override",
                    ));
                }
                // The catalog read is a preflight before the selection is
                // dispatched: a failure here proves no model selection was
                // attempted, so it must be a definite rejection rather than an
                // uncertain native outcome.
                let catalog = match self.catalog().await {
                    Ok(catalog) => catalog,
                    Err(AdapterError::Unsupported) => {
                        return Ok(rejected(
                            RejectCode::Unsupported,
                            "model catalog is unavailable",
                        ))
                    }
                    Err(error) => {
                        return Ok(rejected(
                            RejectCode::Internal,
                            format!("model catalog was unavailable before selection: {error}"),
                        ))
                    }
                };
                let model = if catalog.iter().any(|option| option.id == model) {
                    model.as_str()
                } else {
                    model.strip_prefix("codex/").unwrap_or(&model)
                };
                if !catalog.iter().any(|option| option.id == model) {
                    return Ok(rejected(
                        RejectCode::InvalidRequest,
                        format!("model {model} is not in the advertised catalog"),
                    ));
                }
                if let Some(outcome) = self.prepare_write(&session.0).await? {
                    return Ok(outcome);
                }
                let result = self
                    .rpc
                    .request(
                        method::THREAD_RESUME,
                        json!({"threadId": session.0, "excludeTurns": true, "model": model}),
                    )
                    .await;
                let result = match result {
                    Ok(result) => result,
                    Err(failure) => {
                        return Ok(mutation_failure(
                            failure,
                            "transport failed after thread/resume selection",
                        ))
                    }
                };
                match result {
                    Ok(value) => {
                        let response: ThreadMutationResult = serde_json::from_value(value)
                            .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                        if response.model == model {
                            self.cache_selection(&session.0, Some(model.to_owned()), None)
                                .await;
                            Ok(ExecutionOutcome::Confirmed(Receipt::new(response.model)))
                        } else {
                            Ok(rejected(
                                RejectCode::Conflict,
                                format!(
                                    "native thread kept model {}; 0.130.0 applies a loaded thread's selection on its next turn",
                                    response.model
                                ),
                            ))
                        }
                    }
                    Err(error) => Ok(mutation_rpc_error(
                        error,
                        "thread/resume selection was dispatched but its reply exceeded the frame limit; the native model change may have applied",
                    )),
                }
            }
            NativeCommand::QueueList { .. }
            | NativeCommand::QueueEdit { .. }
            | NativeCommand::QueueRemove { .. }
            | NativeCommand::QueuePromote { .. } => Ok(rejected(
                RejectCode::Unsupported,
                "codex-cli 0.130.0 has no authoritative pending-input queue verb",
            )),
            NativeCommand::AttachmentOpen { .. }
            | NativeCommand::AttachmentPull { .. }
            | NativeCommand::AttachmentClose { .. } => Ok(rejected(
                RejectCode::Unsupported,
                "the Codex connector does not expose attachments",
            )),
        }
    }

    async fn resolve_approval(
        &self,
        request: &ApprovalRequest,
        decision: Decision,
    ) -> Result<ExecutionOutcome, AdapterError> {
        match self
            .state
            .approvals
            .resolve(request, decision, now_unix_ms())
            .await
        {
            Ok(action) => {
                let outcome = self.write_resolution(action).await;
                let written = matches!(outcome, ExecutionOutcome::Confirmed(_));
                self.state
                    .approvals
                    .finish(&request.native_id, written)
                    .await;
                if written {
                    // A native `serverRequest/resolved` for a Hub-decided
                    // approval arrives after `finish` moved the entry out of
                    // the pending set, so publish the confirmed resolution for
                    // watchers here instead of relying on that notification.
                    self.publish(SourceEvent::ApprovalResolved {
                        native_id: request.native_id.clone(),
                    });
                }
                Ok(outcome)
            }
            Err(outcome) => Ok(outcome),
        }
    }

    async fn answer_question(
        &self,
        request: &QuestionRequest,
        answer: QuestionAnswer,
    ) -> Result<ExecutionOutcome, AdapterError> {
        match self
            .state
            .questions
            .answer(request, &answer, now_unix_ms())
            .await
        {
            Ok(QuestionResolveAction::Deferred { receipt }) => {
                Ok(ExecutionOutcome::Confirmed(Receipt::new(receipt)))
            }
            Ok(QuestionResolveAction::Write {
                json_id,
                result,
                receipt,
                batch_id,
                member_ids,
            }) => {
                let outcome = self
                    .write_resolution(ResolveAction::Write {
                        json_id,
                        result,
                        receipt,
                    })
                    .await;
                let written = matches!(outcome, ExecutionOutcome::Confirmed(_));
                self.state.questions.finish_batch(&batch_id, written).await;
                if written {
                    for native_id in member_ids {
                        self.publish(SourceEvent::QuestionResolved { native_id });
                    }
                }
                Ok(outcome)
            }
            Err(outcome) => Ok(outcome),
        }
    }
}

impl CodexConnection {
    /// Load the thread a write targets before dispatching it.
    ///
    /// A fresh `stdio://` App Server does not know sessions that only exist in
    /// the persisted store, so `turn/start` and `thread/fork` would fail with
    /// "not loaded". `thread/resume` is the protocol-level way to load one.
    /// Any failure here happens before the mutation is dispatched, so it is a
    /// definite rejection (`Ok(Some(..))`) rather than an uncertain native
    /// outcome: the turn/interrupt/fork/selection frame never left the adapter.
    /// `thread/resume` itself is a load, not a durable mutation, so reporting it
    /// as a rejection cannot hide a native side effect.
    async fn prepare_write(&self, session: &str) -> Result<Option<ExecutionOutcome>, AdapterError> {
        match self.ensure_thread(session).await {
            Ok(()) => Ok(None),
            Err(AdapterError::Rejected(code)) => Ok(Some(rejected(
                code,
                "this session is no longer available; refresh the session list",
            ))),
            Err(AdapterError::Unsupported) => Ok(Some(rejected(
                RejectCode::Unsupported,
                "this session cannot be loaded for a write",
            ))),
            Err(error) => Ok(Some(rejected(
                RejectCode::Internal,
                format!(
                    "the session could not be loaded before the command was dispatched: {error}"
                ),
            ))),
        }
    }

    /// Whether the cached thread phase proves an active turn.
    ///
    /// The App Server owns the authoritative conflict; this check avoids
    /// dispatching a second `turn/start` at a thread another turn is using and
    /// maps the resulting protocol rejection to `Busy`.
    async fn turn_is_active(&self, session: &str) -> bool {
        self.state
            .threads
            .lock()
            .await
            .get(session)
            .is_some_and(|meta| {
                meta.active_turn.is_some() || meta.status == "active" || meta.summary.running
            })
    }

    /// Resolve the exact active native turn when no live notification or local
    /// turn start populated the connection-local cache.
    ///
    /// The remote `Interrupt` command carries no turn id, so an already-running
    /// turn (started before this connection attached, or after a reconnect)
    /// would otherwise be uninterruptible. Prefer the narrow newest-turns page;
    /// fall back to `thread/read` when the server does not expose the
    /// experimental list verb.
    async fn resolve_active_turn(
        &self,
        session: &NativeSessionId,
    ) -> Result<Option<NativeTurnId>, AdapterError> {
        let result = self
            .rpc
            .request(
                method::THREAD_TURNS_LIST,
                json!({
                    "threadId": session.0,
                    "limit": 4,
                    "itemsView": "notLoaded",
                    "sortDirection": "desc",
                }),
            )
            .await
            .map_err(failure_to_error)?;
        match result {
            Ok(value) => {
                let page: TurnsListResult = serde_json::from_value(value)
                    .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                Ok(active_turn_in(&page.data))
            }
            Err(error)
                if error.message.contains("requires experimentalApi")
                    || crate::protocol::reject_code_for(&error.message) == RejectCode::NotFound =>
            {
                self.resolve_active_turn_via_thread_read(session).await
            }
            Err(error) => Err(rpc_reject_to_error(error)),
        }
    }

    async fn resolve_active_turn_via_thread_read(
        &self,
        session: &NativeSessionId,
    ) -> Result<Option<NativeTurnId>, AdapterError> {
        let result = self
            .rpc
            .request(
                method::THREAD_READ,
                json!({"threadId": session.0, "includeTurns": true}),
            )
            .await
            .map_err(failure_to_error)?;
        match result {
            Ok(value) => {
                let read: ThreadReadResult = serde_json::from_value(value)
                    .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                Ok(active_turn_in(&read.thread.turns))
            }
            Err(error)
                if crate::protocol::reject_code_for(&error.message) == RejectCode::NotFound =>
            {
                Ok(None)
            }
            Err(error) => Err(rpc_reject_to_error(error)),
        }
    }

    /// Scan committed messages newest-first without resuming the thread,
    /// falling back to `thread/read` when `thread/turns/list` requires
    /// `experimentalApi`.
    async fn scan_read_write(
        &self,
        session: &NativeSessionId,
        mut visit: impl FnMut(HistoryMessage) -> bool,
    ) -> Result<(), AdapterError> {
        let mut turn_cursor: Option<String> = None;
        loop {
            let params = shared_history::turns_page(
                &session.0,
                MAX_HISTORY_LIMIT as u32,
                turn_cursor.as_deref(),
            );
            let result = self
                .rpc
                .request(method::THREAD_TURNS_LIST, params)
                .await
                .map_err(failure_to_error)?;
            match result {
                Ok(value) => {
                    let page: TurnsListResult = serde_json::from_value(value)
                        .map_err(|error| AdapterError::Protocol(error.to_string()))?;
                    let mut stopped = false;
                    shared_history::visit_turns(page.data, |message| {
                        stopped = !visit(message);
                        !stopped
                    });
                    if stopped {
                        return Ok(());
                    }
                    let Some(next) = page.next_cursor else {
                        return Ok(());
                    };
                    if turn_cursor.as_deref() == Some(next.as_str()) {
                        return Err(AdapterError::Protocol("Codex turn cursor stalled".into()));
                    }
                    turn_cursor = Some(next);
                }
                Err(error) => {
                    if error.message.contains("not materialized") {
                        return Ok(());
                    }
                    if error.message.contains("requires experimentalApi") {
                        return self.scan_thread_read(session, visit).await;
                    }
                    return Err(history_reject_to_error(error));
                }
            }
        }
    }

    async fn scan_thread_read(
        &self,
        session: &NativeSessionId,
        mut visit: impl FnMut(HistoryMessage) -> bool,
    ) -> Result<(), AdapterError> {
        let result = self
            .rpc
            .request(
                method::THREAD_READ,
                json!({"threadId": session.0, "includeTurns": true}),
            )
            .await
            .map_err(failure_to_error)?;
        let value = match result {
            Ok(value) => value,
            Err(error) if error.message.contains("not materialized") => return Ok(()),
            Err(error) => return Err(history_reject_to_error(error)),
        };
        let read: ThreadReadResult = serde_json::from_value(value)
            .map_err(|error| AdapterError::Protocol(error.to_string()))?;
        // `thread/read` returns turns oldest-first; walk them newest-first so
        // the window sees the same order as the paged verb.
        let mut stopped = false;
        shared_history::visit_turns(read.thread.turns.into_iter().rev(), |message| {
            stopped = !visit(message);
            !stopped
        });
        let _ = stopped;
        Ok(())
    }
}

fn active_turn_in(turns: &[NativeTurn]) -> Option<NativeTurnId> {
    turns
        .iter()
        .find(|turn| turn.status == "inProgress" && !turn.id.is_empty())
        .map(|turn| NativeTurnId(turn.id.clone()))
}

fn item_to_message(item: &NativeItem) -> Option<HistoryMessage> {
    match item {
        NativeItem::UserMessage { id, content } => {
            let text = content
                .iter()
                .filter_map(|input| match input {
                    UserInput::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: id.clone(),
                delivery_id: None,
                role: "user".into(),
                blocks: vec![whalerein_hub::HistoryBlock::Text { text: text.clone() }],
                text,
            })
        }
        NativeItem::AgentMessage { id, text } => Some(HistoryMessage {
            origin_attempt: None,
            authored_at_unix_ms: 0,
            message_id: id.clone(),
            delivery_id: None,
            role: "assistant".into(),
            blocks: vec![whalerein_hub::HistoryBlock::Text { text: text.clone() }],
            text: text.clone(),
        }),
        NativeItem::CommandExecution {
            id,
            command,
            aggregated_output,
            status,
        } => {
            // Command output is the one routinely unbounded tool payload (build
            // logs, `cat`, dependency installs). Bound the row fallback and the
            // ToolActivity result with the shared truncation-marker projection
            // so one live HistoryBatch stays far below the wire frame limit and
            // the output keeps an explicit `…` marker when it was cut.
            let raw = aggregated_output
                .as_deref()
                .filter(|output| !output.is_empty())
                .unwrap_or(command.as_str());
            let text = bound_tool_text(raw, MAX_COMMAND_OUTPUT_BYTES);
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: id.clone(),
                delivery_id: None,
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
                    whalerein_hub::ToolActivity {
                        call_id: id.clone(),
                        name: "commandExecution".into(),
                        summary: whalerein_hub::summarize_tool_arguments(
                            "commandExecution",
                            Some(&json!({ "command": command })),
                        ),
                        progress: None,
                        stages: vec![
                            whalerein_hub::ToolStage::Execution,
                            whalerein_hub::ToolStage::Settlement,
                        ],
                        result: vec![whalerein_hub::ToolResultPart::Text { text: text.clone() }],
                        outcome: command_tool_outcome(*status),
                        failure_code: None,
                        questions: Vec::new(),
                    },
                )],
                text,
            })
        }
        NativeItem::FileChange {
            id,
            changes,
            status,
        } => {
            let summary = file_change_summary(changes);
            let text = file_change_result_text(changes);
            let result = if text.is_empty() {
                Vec::new()
            } else {
                vec![whalerein_hub::ToolResultPart::Text { text: text.clone() }]
            };
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: id.clone(),
                delivery_id: None,
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
                    whalerein_hub::ToolActivity {
                        call_id: id.clone(),
                        name: "fileChange".into(),
                        summary,
                        progress: None,
                        stages: vec![
                            whalerein_hub::ToolStage::Execution,
                            whalerein_hub::ToolStage::Settlement,
                        ],
                        result,
                        outcome: command_tool_outcome(*status),
                        failure_code: None,
                        questions: Vec::new(),
                    },
                )],
                text,
            })
        }
        NativeItem::McpToolCall {
            id,
            server,
            tool,
            status,
            arguments,
            result,
            error,
        } => {
            let name = mcp_tool_name(server, tool);
            let summary = whalerein_hub::summarize_tool_arguments(&name, arguments.as_ref());
            let text = mcp_result_text(error.as_ref(), result.as_ref());
            let result_parts = if text.is_empty() {
                Vec::new()
            } else {
                vec![whalerein_hub::ToolResultPart::Text { text: text.clone() }]
            };
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: id.clone(),
                delivery_id: None,
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
                    whalerein_hub::ToolActivity {
                        call_id: id.clone(),
                        name,
                        summary,
                        progress: None,
                        stages: vec![
                            whalerein_hub::ToolStage::Execution,
                            whalerein_hub::ToolStage::Settlement,
                        ],
                        result: result_parts,
                        outcome: mcp_tool_outcome(*status),
                        failure_code: None,
                        questions: Vec::new(),
                    },
                )],
                text,
            })
        }
        NativeItem::WebSearch { id, query } => {
            let summary = whalerein_hub::summarize_tool_arguments(
                "webSearch",
                Some(&json!({ "query": query })),
            );
            let text = bound_tool_text(query.trim(), 4 * 1024);
            let result = if text.is_empty() {
                Vec::new()
            } else {
                vec![whalerein_hub::ToolResultPart::Text { text: text.clone() }]
            };
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: id.clone(),
                delivery_id: None,
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
                    whalerein_hub::ToolActivity {
                        call_id: id.clone(),
                        name: "webSearch".into(),
                        summary,
                        progress: None,
                        stages: vec![
                            whalerein_hub::ToolStage::Execution,
                            whalerein_hub::ToolStage::Settlement,
                        ],
                        result,
                        outcome: whalerein_hub::ToolOutcome::Succeeded,
                        failure_code: None,
                        questions: Vec::new(),
                    },
                )],
                text,
            })
        }
        NativeItem::Plan { id, text } => Some(HistoryMessage {
            origin_attempt: None,
            authored_at_unix_ms: 0,
            message_id: id.clone(),
            delivery_id: None,
            role: "assistant".into(),
            blocks: vec![whalerein_hub::HistoryBlock::Text { text: text.clone() }],
            text: text.clone(),
        }),
        NativeItem::Reasoning { id, summary } => {
            let text = summary.join("\n");
            if text.trim().is_empty() {
                return None;
            }
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: id.clone(),
                delivery_id: None,
                role: "assistant".into(),
                blocks: vec![whalerein_hub::HistoryBlock::Reasoning { text: text.clone() }],
                text,
            })
        }
        NativeItem::DynamicToolCall {
            id,
            namespace,
            tool,
            status,
            arguments,
            content_items,
            ..
        } => {
            let name = dynamic_tool_name(namespace.as_deref(), tool);
            let summary = whalerein_hub::summarize_tool_arguments(&name, Some(arguments));
            let text = dynamic_tool_result_text(content_items.as_deref());
            let result = if text.is_empty() {
                Vec::new()
            } else {
                vec![whalerein_hub::ToolResultPart::Text { text: text.clone() }]
            };
            Some(tool_message(
                id,
                name,
                summary,
                result,
                dynamic_tool_outcome(*status),
                text,
            ))
        }
        NativeItem::CollabAgentToolCall {
            id,
            tool,
            status,
            receiver_thread_ids,
            agents_states,
            ..
        } => {
            let name = collab_tool_name(*tool);
            let summary = collab_tool_summary(*tool, receiver_thread_ids.len());
            let text = collab_agents_result_text(agents_states);
            let result = if text.is_empty() {
                Vec::new()
            } else {
                vec![whalerein_hub::ToolResultPart::Text { text: text.clone() }]
            };
            Some(tool_message(
                id,
                name.to_string(),
                summary,
                result,
                collab_tool_outcome(*status),
                text,
            ))
        }
        NativeItem::ImageView { id, path } => Some(tool_message(
            id,
            "imageView".into(),
            image_path_summary(path),
            Vec::new(),
            whalerein_hub::ToolOutcome::Succeeded,
            String::new(),
        )),
        NativeItem::ImageGeneration {
            id,
            status,
            saved_path,
            ..
        } => Some(tool_message(
            id,
            "imageGeneration".into(),
            image_generation_summary(saved_path.as_deref()),
            Vec::new(),
            image_generation_outcome(status),
            String::new(),
        )),
        NativeItem::EnteredReviewMode { id, review } => Some(notice_message(
            id,
            whalerein_hub::NoticeCategory::Context,
            review_mode_summary("Review mode entered", review),
        )),
        NativeItem::ExitedReviewMode { id, review } => Some(notice_message(
            id,
            whalerein_hub::NoticeCategory::Context,
            review_mode_summary("Review mode exited", review),
        )),
        NativeItem::ContextCompaction { id } => Some(notice_message(
            id,
            whalerein_hub::NoticeCategory::Compaction,
            "Context compacted".to_string(),
        )),
        // Hook-injected prompt fragments are developer/system prompt plumbing
        // rather than user-visible conversation content, so the item keeps its
        // identity for deduplication but is not projected.
        NativeItem::HookPrompt { .. } => None,
        NativeItem::Other => None,
    }
}

/// Map the native command result state onto the Host tool-outcome vocabulary.
///
/// `item/completed` carries the authoritative final `commandExecution.status`
/// (`completed`, `failed`, `declined`); only `completed` proves success and
/// only `failed` proves an executed command failed. A declined command never
/// ran and this vocabulary has no `declined` outcome, so it stays `Unknown`
/// rather than claiming a failed execution; an unsettled command is unknown
/// too.
fn command_tool_outcome(status: CommandExecutionStatus) -> whalerein_hub::ToolOutcome {
    use whalerein_hub::ToolOutcome;
    match status {
        CommandExecutionStatus::Completed => ToolOutcome::Succeeded,
        CommandExecutionStatus::Failed => ToolOutcome::Failed,
        CommandExecutionStatus::InProgress
        | CommandExecutionStatus::Declined
        | CommandExecutionStatus::Other => ToolOutcome::Unknown,
    }
}

fn mcp_tool_outcome(status: McpToolCallStatus) -> whalerein_hub::ToolOutcome {
    use whalerein_hub::ToolOutcome;
    match status {
        McpToolCallStatus::Completed => ToolOutcome::Succeeded,
        McpToolCallStatus::Failed => ToolOutcome::Failed,
        McpToolCallStatus::InProgress | McpToolCallStatus::Other => ToolOutcome::Unknown,
    }
}

fn tool_started_activity(item: &NativeItem) -> Option<(&str, whalerein_hub::ToolActivity)> {
    let (id, name, summary) = match item {
        NativeItem::CommandExecution { id, command, .. } => (
            id.as_str(),
            "commandExecution".to_string(),
            whalerein_hub::summarize_tool_arguments(
                "commandExecution",
                Some(&json!({ "command": command })),
            ),
        ),
        NativeItem::FileChange { id, changes, .. } => (
            id.as_str(),
            "fileChange".to_string(),
            file_change_summary(changes),
        ),
        NativeItem::McpToolCall {
            id,
            server,
            tool,
            arguments,
            ..
        } => {
            let name = mcp_tool_name(server, tool);
            let summary = whalerein_hub::summarize_tool_arguments(&name, arguments.as_ref());
            (id.as_str(), name, summary)
        }
        NativeItem::WebSearch { id, query } => (
            id.as_str(),
            "webSearch".to_string(),
            whalerein_hub::summarize_tool_arguments("webSearch", Some(&json!({ "query": query }))),
        ),
        NativeItem::DynamicToolCall {
            id,
            namespace,
            tool,
            arguments,
            ..
        } => {
            let name = dynamic_tool_name(namespace.as_deref(), tool);
            let summary = whalerein_hub::summarize_tool_arguments(&name, Some(arguments));
            (id.as_str(), name, summary)
        }
        NativeItem::CollabAgentToolCall {
            id,
            tool,
            receiver_thread_ids,
            ..
        } => (
            id.as_str(),
            collab_tool_name(*tool).to_string(),
            collab_tool_summary(*tool, receiver_thread_ids.len()),
        ),
        NativeItem::ImageView { id, path } => (
            id.as_str(),
            "imageView".to_string(),
            image_path_summary(path),
        ),
        NativeItem::ImageGeneration { id, saved_path, .. } => (
            id.as_str(),
            "imageGeneration".to_string(),
            image_generation_summary(saved_path.as_deref()),
        ),
        _ => return None,
    };
    Some((
        id,
        whalerein_hub::ToolActivity {
            call_id: id.to_string(),
            name,
            summary,
            progress: None,
            stages: vec![whalerein_hub::ToolStage::Preparation],
            result: Vec::new(),
            outcome: whalerein_hub::ToolOutcome::Unspecified,
            failure_code: None,
            questions: Vec::new(),
        },
    ))
}

fn file_change_summary(changes: &[FileChangeEntry]) -> Option<String> {
    let paths: Vec<&str> = changes
        .iter()
        .map(|entry| entry.path.trim())
        .filter(|path| !path.is_empty())
        .collect();
    let first = *paths.first()?;
    let raw = if paths.len() > 1 {
        format!("{first} (+{})", paths.len() - 1)
    } else {
        first.to_string()
    };
    whalerein_hub::summarize_tool_arguments("fileChange", Some(&json!({ "path": raw })))
}

fn file_change_result_text(changes: &[FileChangeEntry]) -> String {
    const MAX_ENTRIES: usize = 50;
    const MAX_BYTES: usize = 8 * 1024;
    let mut lines = Vec::new();
    let total = changes
        .iter()
        .filter(|entry| !entry.path.trim().is_empty())
        .count();
    for entry in changes
        .iter()
        .filter(|entry| !entry.path.trim().is_empty())
        .take(MAX_ENTRIES)
    {
        let path = entry.path.trim();
        if let Some(kind) = entry.kind_label() {
            lines.push(format!("{kind}: {path}"));
        } else {
            lines.push(path.to_string());
        }
    }
    if total > MAX_ENTRIES {
        lines.push(format!("… (+{} more files)", total - MAX_ENTRIES));
    }
    bound_tool_text(&lines.join("\n"), MAX_BYTES)
}

fn mcp_tool_name(server: &str, tool: &str) -> String {
    let server = server.trim();
    let tool = tool.trim();
    match (server.is_empty(), tool.is_empty()) {
        (false, false) => format!("mcp:{server}/{tool}"),
        (true, false) => format!("mcp:{tool}"),
        (false, true) => format!("mcp:{server}"),
        (true, true) => "mcpToolCall".into(),
    }
}

fn mcp_result_text(error: Option<&Value>, result: Option<&Value>) -> String {
    const MAX_ERROR_BYTES: usize = 4 * 1024;
    const MAX_RESULT_BYTES: usize = 8 * 1024;
    if let Some(error) = error {
        let message = error
            .as_str()
            .or_else(|| error.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if let Some(message) = message {
            return bound_tool_text(message, MAX_ERROR_BYTES);
        }
        return bound_tool_text(&error.to_string(), MAX_ERROR_BYTES);
    }
    let Some(result) = result else {
        return String::new();
    };
    if let Some(text) = result.as_str() {
        return bound_tool_text(text.trim(), MAX_RESULT_BYTES);
    }
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        let parts: Vec<&str> = content
            .iter()
            .filter_map(|entry| entry.get("text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect();
        if !parts.is_empty() {
            return bound_tool_text(&parts.join("\n"), MAX_RESULT_BYTES);
        }
    }
    bound_tool_text(&result.to_string(), MAX_RESULT_BYTES)
}

/// One tool-activity history row. `text` is the row fallback so a client with
/// no rich-block support still renders a plain result.
fn tool_message(
    id: &str,
    name: String,
    summary: Option<String>,
    result: Vec<whalerein_hub::ToolResultPart>,
    outcome: whalerein_hub::ToolOutcome,
    text: String,
) -> HistoryMessage {
    HistoryMessage {
        origin_attempt: None,
        authored_at_unix_ms: 0,
        message_id: id.to_string(),
        delivery_id: None,
        role: "tool".into(),
        blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
            whalerein_hub::ToolActivity {
                call_id: id.to_string(),
                name,
                summary,
                progress: None,
                stages: vec![
                    whalerein_hub::ToolStage::Execution,
                    whalerein_hub::ToolStage::Settlement,
                ],
                result,
                outcome,
                failure_code: None,
                questions: Vec::new(),
            },
        )],
        text,
    }
}

/// One typed notice row (review mode, context compaction).
fn notice_message(
    id: &str,
    category: whalerein_hub::NoticeCategory,
    summary: String,
) -> HistoryMessage {
    HistoryMessage {
        origin_attempt: None,
        authored_at_unix_ms: 0,
        message_id: id.to_string(),
        delivery_id: None,
        role: "notice".into(),
        blocks: vec![whalerein_hub::HistoryBlock::Notice(
            whalerein_hub::NoticeContent {
                category,
                state: whalerein_hub::NoticeState::Completed,
                summary: Some(summary.clone()),
            },
        )],
        text: summary,
    }
}

/// Wire-shaped tool name for a dynamic tool call.
fn dynamic_tool_name(namespace: Option<&str>, tool: &str) -> String {
    let tool = tool.trim();
    let namespace = namespace.map(str::trim).filter(|value| !value.is_empty());
    match (namespace, tool.is_empty()) {
        (Some(namespace), false) => format!("dynamic:{namespace}.{tool}"),
        (Some(namespace), true) => format!("dynamic:{namespace}"),
        (None, false) => format!("dynamic:{tool}"),
        (None, true) => "dynamicToolCall".to_string(),
    }
}

/// Text-only projection of a dynamic tool call's output items.
///
/// Image outputs are not projected: the adapter has no attachment pipeline for
/// them and their URL can be arbitrarily large.
fn dynamic_tool_result_text(items: Option<&[crate::protocol::DynamicToolOutputItem]>) -> String {
    const MAX_RESULT_BYTES: usize = 8 * 1024;
    let Some(items) = items else {
        return String::new();
    };
    let parts: Vec<&str> = items
        .iter()
        .filter_map(|item| match item {
            crate::protocol::DynamicToolOutputItem::InputText { text } => Some(text.trim()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .collect();
    if parts.is_empty() {
        return String::new();
    }
    bound_tool_text(&parts.join("\n"), MAX_RESULT_BYTES)
}

fn dynamic_tool_outcome(
    status: crate::protocol::DynamicToolCallStatus,
) -> whalerein_hub::ToolOutcome {
    use crate::protocol::DynamicToolCallStatus;
    use whalerein_hub::ToolOutcome;
    match status {
        DynamicToolCallStatus::Completed => ToolOutcome::Succeeded,
        DynamicToolCallStatus::Failed => ToolOutcome::Failed,
        DynamicToolCallStatus::InProgress | DynamicToolCallStatus::Other => ToolOutcome::Unknown,
    }
}

fn collab_tool_name(tool: crate::protocol::CollabAgentTool) -> &'static str {
    use crate::protocol::CollabAgentTool;
    match tool {
        CollabAgentTool::SpawnAgent => "collab:spawnAgent",
        CollabAgentTool::SendInput => "collab:sendInput",
        CollabAgentTool::ResumeAgent => "collab:resumeAgent",
        CollabAgentTool::Wait => "collab:wait",
        CollabAgentTool::CloseAgent => "collab:closeAgent",
        CollabAgentTool::Other => "collab:other",
    }
}

/// Structural summary of a collaboration call. The prompt, model and thread ids
/// are deliberately not projected: the row only states which tool ran and how
/// many target agents it addressed.
fn collab_tool_summary(tool: crate::protocol::CollabAgentTool, receivers: usize) -> Option<String> {
    let name = collab_tool_name(tool);
    if receivers == 0 {
        return Some(name.to_string());
    }
    let unit = if receivers == 1 { "agent" } else { "agents" };
    Some(format!("{name} · {receivers} {unit}"))
}

/// Counts of the target agents' last known states, in a fixed order so the row
/// is stable across runs. Thread ids and agent messages are never projected.
fn collab_agents_result_text(
    states: &HashMap<String, crate::protocol::CollabAgentState>,
) -> String {
    use crate::protocol::CollabAgentStatus;
    const MAX_RESULT_BYTES: usize = 4 * 1024;
    if states.is_empty() {
        return String::new();
    }
    let order = [
        (CollabAgentStatus::PendingInit, "pendingInit"),
        (CollabAgentStatus::Running, "running"),
        (CollabAgentStatus::Interrupted, "interrupted"),
        (CollabAgentStatus::Completed, "completed"),
        (CollabAgentStatus::Errored, "errored"),
        (CollabAgentStatus::Shutdown, "shutdown"),
        (CollabAgentStatus::NotFound, "notFound"),
        (CollabAgentStatus::Other, "unknown"),
    ];
    let parts: Vec<String> = order
        .iter()
        .filter_map(|(wanted, label)| {
            let count = states
                .values()
                .filter(|state| state.status == *wanted)
                .count();
            (count > 0).then(|| format!("{label} {count}"))
        })
        .collect();
    bound_tool_text(&format!("agents: {}", parts.join(", ")), MAX_RESULT_BYTES)
}

fn collab_tool_outcome(
    status: crate::protocol::CollabAgentToolCallStatus,
) -> whalerein_hub::ToolOutcome {
    use crate::protocol::CollabAgentToolCallStatus;
    use whalerein_hub::ToolOutcome;
    match status {
        CollabAgentToolCallStatus::Completed => ToolOutcome::Succeeded,
        CollabAgentToolCallStatus::Failed => ToolOutcome::Failed,
        CollabAgentToolCallStatus::InProgress | CollabAgentToolCallStatus::Other => {
            ToolOutcome::Unknown
        }
    }
}

/// Sanitized, single-line summary of the image path an `imageView` inspected.
fn image_path_summary(path: &str) -> Option<String> {
    whalerein_hub::summarize_tool_arguments("fileChange", Some(&json!({ "path": path })))
}

/// Summary of a generated image. Only the saved path is projected; the inline
/// result payload and the revised prompt are not.
fn image_generation_summary(saved_path: Option<&str>) -> Option<String> {
    saved_path
        .and_then(image_path_summary)
        .or_else(|| Some("generated image".to_string()))
}

fn image_generation_outcome(status: &str) -> whalerein_hub::ToolOutcome {
    use whalerein_hub::ToolOutcome;
    match status.trim() {
        "completed" => ToolOutcome::Succeeded,
        "failed" => ToolOutcome::Failed,
        _ => ToolOutcome::Unknown,
    }
}

/// Single-line notice summary for an entered/exited review-mode item.
fn review_mode_summary(prefix: &str, review: &str) -> String {
    match review.lines().map(str::trim).find(|line| !line.is_empty()) {
        Some(detail) => bound_tool_text(&format!("{prefix}: {detail}"), 512),
        None => prefix.to_string(),
    }
}

fn bound_tool_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Maximum bytes of native error detail carried by a terminal Codex notice.
const MAX_ERROR_NOTICE_DETAIL_BYTES: usize = 480;
/// Maximum bytes of a terminal Codex error notice summary.
const MAX_ERROR_NOTICE_BYTES: usize = 512;

/// Human-readable summary for a terminal (non-retryable) native `error`.
///
/// The native message is sanitized to one line and bounded so a huge or
/// control-laden provider error cannot bloat the committed notice row.
fn error_notice_summary(detail: Option<&str>) -> String {
    let detail = detail.map(sanitize_notice_detail).unwrap_or_default();
    if detail.is_empty() {
        return "Codex reported an error".into();
    }
    bound_tool_text(
        &format!("Codex reported an error: {detail}"),
        MAX_ERROR_NOTICE_BYTES,
    )
}

/// Collapse whitespace and control characters into single spaces and cut the
/// text at a UTF-8 boundary, appending the shared `…` truncation marker when
/// the detail had to be cut.
fn sanitize_notice_detail(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    let mut truncated = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        let extra = usize::from(pending_space);
        if out.len() + extra + ch.len_utf8() > MAX_ERROR_NOTICE_DETAIL_BYTES {
            truncated = true;
            break;
        }
        if pending_space {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    if truncated {
        out.push('…');
    }
    out
}

fn thread_title(thread: &NativeThread) -> String {
    match &thread.name {
        Some(name) if !name.is_empty() => truncate_title(name),
        _ => truncate_title(&thread.preview),
    }
}

fn truncate_title(title: &str) -> String {
    let first = title
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut title: String = first.trim().chars().take(160).collect();
    if title.is_empty() {
        title = "Untitled".into();
    }
    title
}

/// Whether a live history batch names an item that the baseline snapshot
/// provably covers.
///
/// This is an id-membership test, not an ordering comparison: the pinned
/// `codex-cli 0.130.0` protocol provides no sequence or epoch that could place a
/// batch relative to the baseline cursor. Tool preparation batches use a
/// `tool-start:<id>` cursor but describe the same native item, so the prefix is
/// stripped before the lookup. Batches that name an item outside the snapshot
/// stay unclassified and are forwarded (see [`BASELINE_SNAPSHOT_MESSAGES`]).
fn history_batch_in_baseline(cursor: &HistoryCursor, baseline: &HashSet<String>) -> bool {
    shared_history::cursor_message_id(cursor)
        .or_else(|| cursor.0.strip_prefix(TOOL_START_CURSOR_PREFIX))
        .is_some_and(|item| baseline.contains(item))
}

fn event_matches(event: &SourceEvent, session: &NativeSessionId) -> bool {
    match event {
        SourceEvent::SessionUpserted(summary) => &summary.native_id == session,
        SourceEvent::SessionWithdrawn { native_id } => native_id == session,
        SourceEvent::HistoryBatch { session: event, .. } => event == session,
        SourceEvent::HistoryReset { session: event, .. } => event == session,
        SourceEvent::Live { session: event, .. } => event == session,
        SourceEvent::ApprovalRequested(request) => &request.session == session,
        SourceEvent::QuestionRequested(request) => &request.session == session,
        // Resolved events only carry the native reference; the Host maps it
        // back. Deliver them to every watcher rather than dropping the signal.
        SourceEvent::ApprovalResolved { .. } | SourceEvent::QuestionResolved { .. } => true,
        SourceEvent::QuestionsChanged { session: event } => event == session,
        SourceEvent::RunPhaseChanged { session: event, .. } => event == session,
        SourceEvent::QueueChanged { session: event, .. } => event == session,
        SourceEvent::Gap { scope, .. } => scope.as_str() == session.0 || scope == "codex",
    }
}

/// Whether a watch subscriber asked for this event class. Direct embedders can
/// observe only conversation, only approvals, only questions, or any mix;
/// session lifecycle, queue and gap signals are view bookkeeping and always
/// pass so a watcher can still tell that its view is stale.
fn interest_matches(event: &SourceEvent, interests: &Interests) -> bool {
    match event {
        // Omission/error notices ride HistoryBatch as bookkeeping about the
        // view itself, so a watcher with no conversation interest still sees
        // that content was omitted or the source reported a failure.
        SourceEvent::HistoryBatch { messages, .. } => {
            interests.conversation || messages.iter().any(|message| message.role == "notice")
        }
        SourceEvent::HistoryReset { .. }
        | SourceEvent::Live { .. }
        | SourceEvent::RunPhaseChanged { .. } => interests.conversation,
        SourceEvent::QuestionRequested(_)
        | SourceEvent::QuestionResolved { .. }
        | SourceEvent::QuestionsChanged { .. } => interests.questions,
        SourceEvent::ApprovalRequested(_) | SourceEvent::ApprovalResolved { .. } => {
            interests.approvals
        }
        SourceEvent::SessionUpserted(_)
        | SourceEvent::SessionWithdrawn { .. }
        | SourceEvent::QueueChanged { .. }
        | SourceEvent::Gap { .. } => true,
    }
}

fn source_event_to_activity(event: SourceEvent) -> Option<whalerein_hub::ActivityEvent> {
    match event {
        SourceEvent::RunPhaseChanged { session, running } => {
            Some(whalerein_hub::ActivityEvent::RunPhaseChanged { session, running })
        }
        SourceEvent::Live {
            session,
            update: crate::LiveUpdate::Ended { committed, .. },
            ..
        } => Some(whalerein_hub::ActivityEvent::TurnEnded { session, committed }),
        SourceEvent::ApprovalRequested(request) => {
            Some(whalerein_hub::ActivityEvent::AttentionChanged {
                session: request.session,
            })
        }
        SourceEvent::QuestionRequested(request) => {
            Some(whalerein_hub::ActivityEvent::AttentionChanged {
                session: request.session,
            })
        }
        SourceEvent::QuestionsChanged { session } => {
            Some(whalerein_hub::ActivityEvent::AttentionChanged { session })
        }
        SourceEvent::ApprovalResolved { .. } | SourceEvent::QuestionResolved { .. } => {
            Some(whalerein_hub::ActivityEvent::AttentionChangedAll)
        }
        SourceEvent::SessionWithdrawn { native_id } => {
            Some(whalerein_hub::ActivityEvent::SessionWithdrawn { session: native_id })
        }
        SourceEvent::Gap { reason, .. } => Some(whalerein_hub::ActivityEvent::Gap { reason }),
        SourceEvent::SessionUpserted(_)
        | SourceEvent::HistoryBatch { .. }
        | SourceEvent::HistoryReset { .. }
        | SourceEvent::Live { .. }
        | SourceEvent::QueueChanged { .. } => None,
    }
}

fn failure_to_error(failure: RpcFailure) -> AdapterError {
    let kind = match failure.kind {
        crate::rpc::FailureKind::Timeout => "timeout",
        crate::rpc::FailureKind::Transport => "transport",
        crate::rpc::FailureKind::NotSent => "not sent",
    };
    AdapterError::Transport(format!("{kind}: {}", failure.detail))
}

/// A mutation whose frame provably never entered the transport writer queue
/// has no native effect, so it must not be recorded as an uncertain outcome.
/// Failures after queueing keep the uncertain classification.
fn mutation_failure(failure: RpcFailure, dispatched_detail: impl Into<String>) -> ExecutionOutcome {
    if failure.kind == crate::rpc::FailureKind::NotSent {
        rejected(
            RejectCode::Internal,
            format!("request was not sent: {}", failure.detail),
        )
    } else {
        ExecutionOutcome::Unknown {
            detail: dispatched_detail.into(),
        }
    }
}

/// Classify an RPC `error` reply for an already-dispatched mutation.
///
/// A native JSON-RPC rejection stays a definite `Rejected`. The synthetic
/// client-side `-32000 "Codex reply exceeds frame limit"` is generated only
/// after the native reply arrived (both WebSocket and stdio isolate it as a
/// per-request error), proving the native side may have executed the mutation;
/// it must therefore be `Unknown` (retry-safe), matching `mutation_failure` for
/// transport failures after dispatch.
fn mutation_rpc_error(
    error: crate::protocol::RpcError,
    uncertain_detail: impl Into<String>,
) -> ExecutionOutcome {
    if error.is_oversized_reply() {
        ExecutionOutcome::Unknown {
            detail: uncertain_detail.into(),
        }
    } else {
        rejected(
            crate::protocol::reject_code_for(&error.message),
            error.message,
        )
    }
}

fn rpc_reject_to_error(error: crate::protocol::RpcError) -> AdapterError {
    let code = crate::protocol::reject_code_for(&error.message);
    match code {
        RejectCode::Unsupported => AdapterError::Unsupported,
        RejectCode::NotFound => AdapterError::Protocol(error.message),
        _ => AdapterError::Protocol(format!("{} ({})", error.message, code.wire_code())),
    }
}

/// Native rejection on a history scan. A thread removed after it was cached is
/// a definite not-found (also consumed by the read-only watch poll loop), not
/// an uncertain protocol failure; other wording keeps the generic read class.
/// A thread with no persisted rollout yet keeps its "not materialized" wording
/// so the scan can project it as empty history instead of a missing thread.
fn history_reject_to_error(error: crate::protocol::RpcError) -> AdapterError {
    if crate::protocol::reject_code_for(&error.message) == RejectCode::NotFound {
        if error
            .message
            .to_ascii_lowercase()
            .contains("not materialized")
        {
            return AdapterError::Protocol(error.message);
        }
        return AdapterError::Rejected(RejectCode::NotFound);
    }
    rpc_reject_to_error(error)
}

/// Compute the store id for a data root so attach can build `ScopeEvidence`.
pub(crate) fn store_id(codex_home: &Path) -> String {
    store_id_for(codex_home)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        ApprovalRequest, HistoryCursor, HistoryMessage, NativeSessionId, NativeTurnId,
        QuestionOption, QuestionRequest, ScopeProof, SessionSummary, SourceEvent,
    };
    use crate::AgentConnection;

    fn item_id(id: &str) -> NativeItem {
        NativeItem::AgentMessage {
            id: id.into(),
            text: String::new(),
        }
    }

    #[test]
    fn item_mapping_covers_each_native_shape() {
        let user = NativeItem::UserMessage {
            id: "u".into(),
            content: vec![
                crate::protocol::UserInput::Text { text: "one".into() },
                crate::protocol::UserInput::Text { text: "two".into() },
                crate::protocol::UserInput::Image {
                    url: "https://example.invalid".into(),
                },
            ],
        };
        let message = item_to_message(&user).unwrap();
        assert_eq!(message.role, "user");
        assert_eq!(message.text, "one\ntwo");

        let empty_user = NativeItem::UserMessage {
            id: "u2".into(),
            content: vec![crate::protocol::UserInput::Image {
                url: "https://example.invalid".into(),
            }],
        };
        assert_eq!(item_to_message(&empty_user).unwrap().text, "");

        let agent = NativeItem::AgentMessage {
            id: "a".into(),
            text: "hi".into(),
        };
        let message = item_to_message(&agent).unwrap();
        assert_eq!(message.role, "assistant");
        assert_eq!(message.text, "hi");

        let command = NativeItem::CommandExecution {
            id: "c".into(),
            command: "ls".into(),
            aggregated_output: Some("files".into()),
            status: CommandExecutionStatus::Completed,
        };
        let command_message = item_to_message(&command).unwrap();
        assert_eq!(command_message.text, "files");
        match &command_message.blocks[0] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert_eq!(activity.call_id, "c");
                assert_eq!(activity.name, "commandExecution");
                assert_eq!(activity.summary.as_deref(), Some("ls"));
                assert_eq!(
                    activity.stages,
                    vec![
                        whalerein_hub::ToolStage::Execution,
                        whalerein_hub::ToolStage::Settlement
                    ]
                );
                assert_eq!(
                    activity.result,
                    vec![whalerein_hub::ToolResultPart::Text {
                        text: "files".into()
                    }]
                );
                assert_eq!(
                    activity.outcome,
                    whalerein_hub::ToolOutcome::Succeeded,
                    "a completed command reports success"
                );
            }
            other => panic!("expected tool activity, got {other:?}"),
        }
        let reasoning = NativeItem::Reasoning {
            id: "r".into(),
            summary: vec!["why".into(), "because".into()],
        };
        let reasoning = item_to_message(&reasoning).unwrap();
        assert_eq!(reasoning.text, "why\nbecause");
        assert!(matches!(
            reasoning.blocks[0],
            whalerein_hub::HistoryBlock::Reasoning { ref text } if text == "why\nbecause"
        ));
        let empty_output = NativeItem::CommandExecution {
            id: "c2".into(),
            command: "pwd".into(),
            aggregated_output: Some(String::new()),
            status: CommandExecutionStatus::Failed,
        };
        let empty_message = item_to_message(&empty_output).unwrap();
        assert_eq!(empty_message.text, "pwd");
        assert!(matches!(
            &empty_message.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.outcome == whalerein_hub::ToolOutcome::Failed
        ));
        let no_output = NativeItem::CommandExecution {
            id: "c3".into(),
            command: "whoami".into(),
            aggregated_output: None,
            status: CommandExecutionStatus::Declined,
        };
        let message = item_to_message(&no_output).unwrap();
        assert_eq!(message.role, "tool");
        assert_eq!(message.text, "whoami");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.outcome == whalerein_hub::ToolOutcome::Unknown
        ));

        let plan = NativeItem::Plan {
            id: "p".into(),
            text: "step".into(),
        };
        assert_eq!(item_to_message(&plan).unwrap().text, "step");

        let reasoning = NativeItem::Reasoning {
            id: "r".into(),
            summary: vec![],
        };
        assert!(item_to_message(&reasoning).is_none());
        assert!(item_to_message(&NativeItem::Other).is_none());
        assert_eq!(item_id("x").id(), Some("x"));
    }

    #[test]
    fn item_mapping_covers_the_remaining_0_130_item_types() {
        use crate::protocol::{
            CollabAgentState, CollabAgentStatus, CollabAgentTool, CollabAgentToolCallStatus,
            DynamicToolCallStatus, DynamicToolOutputItem,
        };

        let dynamic = NativeItem::DynamicToolCall {
            id: "d1".into(),
            namespace: Some("workspace".into()),
            tool: "read".into(),
            status: DynamicToolCallStatus::Completed,
            arguments: json!({ "path": "src/main.rs", "body": "not allowlisted" }),
            content_items: Some(vec![
                DynamicToolOutputItem::InputText {
                    text: "file body".into(),
                },
                DynamicToolOutputItem::InputImage {
                    image_url: "data:image/png;base64,AAAA".into(),
                },
            ]),
            duration_ms: Some(12),
            success: Some(true),
        };
        let message = item_to_message(&dynamic).unwrap();
        assert_eq!(message.role, "tool");
        assert_eq!(message.text, "file body");
        match &message.blocks[0] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert_eq!(activity.name, "dynamic:workspace.read");
                assert_eq!(
                    activity.summary.as_deref(),
                    Some("src/main.rs"),
                    "dynamic tool arguments use the shared allowlisted summarizer"
                );
                assert_eq!(activity.outcome, whalerein_hub::ToolOutcome::Succeeded);
                assert_eq!(
                    activity.result,
                    vec![whalerein_hub::ToolResultPart::Text {
                        text: "file body".into()
                    }],
                    "only text output items are projected"
                );
            }
            other => panic!("expected tool activity, got {other:?}"),
        }
        let started = tool_started_activity(&dynamic).expect("dynamic tool start");
        assert_eq!(started.0, "d1");
        assert_eq!(started.1.name, "dynamic:workspace.read");
        assert_eq!(
            started.1.stages,
            vec![whalerein_hub::ToolStage::Preparation]
        );

        let failed_dynamic = NativeItem::DynamicToolCall {
            id: "d2".into(),
            namespace: None,
            tool: "lookup".into(),
            status: DynamicToolCallStatus::Failed,
            arguments: json!({ "name": "lookup" }),
            content_items: Some(vec![DynamicToolOutputItem::InputImage {
                image_url: "data:image/png;base64,AAAA".into(),
            }]),
            duration_ms: None,
            success: None,
        };
        let failed = item_to_message(&failed_dynamic).unwrap();
        assert_eq!(failed.text, "");
        assert!(matches!(
            &failed.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.name == "dynamic:lookup"
                    && activity.outcome == whalerein_hub::ToolOutcome::Failed
                    && activity.result.is_empty()
        ));

        let mut states = HashMap::new();
        states.insert(
            "t1".to_string(),
            CollabAgentState {
                status: CollabAgentStatus::Completed,
                message: Some("done".into()),
            },
        );
        states.insert(
            "t2".to_string(),
            CollabAgentState {
                status: CollabAgentStatus::Running,
                message: None,
            },
        );
        let collab = NativeItem::CollabAgentToolCall {
            id: "cb1".into(),
            tool: CollabAgentTool::SpawnAgent,
            status: CollabAgentToolCallStatus::Completed,
            sender_thread_id: "t0".into(),
            receiver_thread_ids: vec!["t1".into(), "t2".into()],
            agents_states: states.clone(),
            model: Some("gpt-5".into()),
            prompt: Some("do the thing".into()),
        };
        let message = item_to_message(&collab).unwrap();
        assert_eq!(message.role, "tool");
        assert_eq!(message.text, "agents: running 1, completed 1");
        match &message.blocks[0] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert_eq!(activity.name, "collab:spawnAgent");
                assert_eq!(
                    activity.summary.as_deref(),
                    Some("collab:spawnAgent · 2 agents"),
                    "the collaboration summary is structural, never the prompt"
                );
                assert_eq!(activity.outcome, whalerein_hub::ToolOutcome::Succeeded);
                let detail = match &activity.result[0] {
                    whalerein_hub::ToolResultPart::Text { text } => text,
                    other => panic!("expected text result, got {other:?}"),
                };
                assert!(
                    !detail.contains("t1") && !detail.contains("done"),
                    "agent thread ids and messages must not be projected: {detail}"
                );
            }
            other => panic!("expected tool activity, got {other:?}"),
        }
        let started = tool_started_activity(&collab).expect("collab tool start");
        assert_eq!(started.1.name, "collab:spawnAgent");

        let image_view = NativeItem::ImageView {
            id: "iv1".into(),
            path: "/tmp/shot.png".into(),
        };
        let message = item_to_message(&image_view).unwrap();
        assert_eq!(message.text, "");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.name == "imageView"
                    && activity.summary.as_deref() == Some("/tmp/shot.png")
                    && activity.outcome == whalerein_hub::ToolOutcome::Succeeded
        ));
        assert_eq!(
            tool_started_activity(&image_view)
                .expect("image view start")
                .1
                .name,
            "imageView"
        );

        let generated = NativeItem::ImageGeneration {
            id: "ig1".into(),
            status: "completed".into(),
            result: "data:image/png;base64,AAAA".into(),
            revised_prompt: Some("a cat".into()),
            saved_path: Some("/tmp/generated.png".into()),
        };
        let message = item_to_message(&generated).unwrap();
        assert_eq!(message.text, "");
        match &message.blocks[0] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert_eq!(activity.name, "imageGeneration");
                assert_eq!(activity.summary.as_deref(), Some("/tmp/generated.png"));
                assert_eq!(activity.outcome, whalerein_hub::ToolOutcome::Succeeded);
                assert!(
                    activity.result.is_empty(),
                    "the inline image payload is never projected"
                );
            }
            other => panic!("expected tool activity, got {other:?}"),
        }
        let failed_generation = NativeItem::ImageGeneration {
            id: "ig2".into(),
            status: "failed".into(),
            result: String::new(),
            revised_prompt: None,
            saved_path: None,
        };
        let message = item_to_message(&failed_generation).unwrap();
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.summary.as_deref() == Some("generated image")
                    && activity.outcome == whalerein_hub::ToolOutcome::Failed
        ));

        let entered = NativeItem::EnteredReviewMode {
            id: "rv1".into(),
            review: "\n  Review the working tree\nsecond line".into(),
        };
        let message = item_to_message(&entered).unwrap();
        assert_eq!(message.role, "notice");
        assert_eq!(message.text, "Review mode entered: Review the working tree");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::Context
                    && notice.state == whalerein_hub::NoticeState::Completed
                    && notice.summary.as_deref()
                        == Some("Review mode entered: Review the working tree")
        ));
        assert!(tool_started_activity(&entered).is_none());

        let exited = NativeItem::ExitedReviewMode {
            id: "rv2".into(),
            review: String::new(),
        };
        assert_eq!(item_to_message(&exited).unwrap().text, "Review mode exited");

        let compaction = NativeItem::ContextCompaction { id: "cc1".into() };
        let message = item_to_message(&compaction).unwrap();
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::Compaction
                    && notice.summary.as_deref() == Some("Context compacted")
        ));

        let hook = NativeItem::HookPrompt {
            id: "hp1".into(),
            fragments: vec![crate::protocol::HookPromptFragment {
                hook_run_id: "h1".into(),
                text: "injected".into(),
            }],
        };
        assert!(
            item_to_message(&hook).is_none(),
            "hook prompt plumbing is parsed but not projected"
        );
        assert_eq!(hook.id(), Some("hp1"));
        assert!(tool_started_activity(&NativeItem::Other).is_none());
    }

    /// Command output is the one unbounded tool result in the projection.
    /// Both the row fallback and the ToolActivity result must use the bounded
    /// tool-text projection so a multi-megabyte `aggregatedOutput` cannot turn
    /// one live HistoryBatch into an unencodable relay frame.
    #[test]
    fn command_execution_output_projection_is_bounded() {
        let huge = format!("HEAD{}TAIL", "x".repeat(1_200_000));
        let item = NativeItem::CommandExecution {
            id: "c-huge".into(),
            command: "cat build.log".into(),
            aggregated_output: Some(huge),
            status: CommandExecutionStatus::Completed,
        };
        let message = item_to_message(&item).expect("command message");
        let bound = 8 * 1024 + '…'.len_utf8();
        assert!(
            message.text.len() <= bound,
            "command text must be bounded, got {} bytes",
            message.text.len()
        );
        assert!(message.text.starts_with("HEAD"));
        assert!(message.text.ends_with('…'));
        assert!(!message.text.contains("TAIL"));
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &message.blocks[0] else {
            panic!("expected ToolActivity");
        };
        let whalerein_hub::ToolResultPart::Text { text } = &activity.result[0] else {
            panic!("expected the command result text");
        };
        assert_eq!(text, &message.text);
        assert!(serde_json::to_vec(&message).unwrap().len() < 64 * 1024);

        // The command fallback (no captured output) is bounded the same way.
        let fallback = NativeItem::CommandExecution {
            id: "c-command".into(),
            command: format!("bash -c '{}'", "y".repeat(1_200_000)),
            aggregated_output: None,
            status: CommandExecutionStatus::Completed,
        };
        let fallback = item_to_message(&fallback).expect("command message");
        assert!(fallback.text.len() <= bound);
        assert!(fallback.text.starts_with("bash -c '"));
        assert!(fallback.text.ends_with('…'));

        // Normal output stays byte-identical.
        let small = NativeItem::CommandExecution {
            id: "c-small".into(),
            command: "printf ok".into(),
            aggregated_output: Some("ok".into()),
            status: CommandExecutionStatus::Completed,
        };
        let small = item_to_message(&small).expect("command message");
        assert_eq!(small.text, "ok");
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &small.blocks[0] else {
            panic!("expected ToolActivity");
        };
        let whalerein_hub::ToolResultPart::Text { text } = &activity.result[0] else {
            panic!("expected the command result text");
        };
        assert_eq!(text, "ok");
    }

    #[test]
    fn titles_prefer_the_native_name_and_truncate_to_one_line() {
        let thread = crate::protocol::NativeThread {
            id: "t".into(),
            name: Some("  named thread\nsecond line".into()),
            preview: "preview".into(),
            ..Default::default()
        };
        assert_eq!(thread_title(&thread), "named thread");
        let unnamed = crate::protocol::NativeThread {
            id: "t".into(),
            name: Some(String::new()),
            preview: "first preview line\nmore".into(),
            ..Default::default()
        };
        assert_eq!(thread_title(&unnamed), "first preview line");
        let blank = crate::protocol::NativeThread {
            id: "t".into(),
            name: None,
            preview: "\n   \n".into(),
            ..Default::default()
        };
        assert_eq!(thread_title(&blank), "Untitled");
        let long = "x".repeat(200);
        assert_eq!(truncate_title(&long).len(), 160);
    }

    #[test]
    fn history_window_reports_the_attested_cut_and_message_roles() {
        let mut window = shared_history::Window::try_new(None, None, 10, 0).unwrap();
        let turn = crate::protocol::NativeTurn {
            id: "t".into(),
            items: vec![
                NativeItem::UserMessage {
                    id: "u".into(),
                    content: vec![crate::protocol::UserInput::Text { text: "q".into() }],
                },
                NativeItem::Reasoning {
                    id: "r".into(),
                    summary: vec![],
                },
            ],
            ..Default::default()
        };
        for item in turn.items.iter().rev() {
            if let Some(message) = item_to_message(item) {
                window.push(message);
            }
        }
        let history = window.finish().unwrap();
        assert!(history.complete);
        assert_eq!(
            history.head_cursor,
            Some(HistoryCursor("codex-item:u".into()))
        );
        assert!(history.next_cursor.is_none());
        assert_eq!(history.messages.len(), 1);
        assert_eq!(history.messages[0].role, "user");

        let empty = shared_history::Window::try_new(None, None, 10, 0)
            .unwrap()
            .finish()
            .unwrap();
        assert!(empty.complete);
        assert_eq!(empty.head_cursor, Some(shared_history::empty_cursor()));
        assert!(empty.next_cursor.is_none());
    }

    fn summary(id: &str) -> SessionSummary {
        SessionSummary {
            native_id: NativeSessionId(id.into()),
            title: "title".into(),
            cwd: None,
            updated_at_unix_ms: 0,
            scope: ScopeProof {
                store_id: None,
                proved_membership: false,
                evidence: String::new(),
            },
            verified_target: false,
            running: false,
            queued_prompts: 0,
            archived: false,
            needs_confirmation: false,
        }
    }

    fn approval(session: &str) -> ApprovalRequest {
        ApprovalRequest {
            native_id: "a".into(),
            session: NativeSessionId(session.into()),
            turn: None,
            tool_name: "commandExecution".into(),
            call_id: "item".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms: 1,
            native_guard: String::new(),
        }
    }

    fn question(session: &str) -> QuestionRequest {
        QuestionRequest {
            native_id: "q".into(),
            session: NativeSessionId(session.into()),
            turn: None,
            prompt: "pick".into(),
            options: vec![QuestionOption {
                id: "yes".into(),
                label: "Yes".into(),
            }],
            allows_free_text: false,
            answers: Some(1),
            version: 1,
            expires_at_unix_ms: 1,
            native_guard: String::new(),
        }
    }

    #[test]
    fn event_matching_routes_session_scoped_and_global_events() {
        let target = NativeSessionId("s1".into());
        let other = NativeSessionId("s2".into());

        assert!(event_matches(
            &SourceEvent::SessionUpserted(summary("s1")),
            &target
        ));
        assert!(!event_matches(
            &SourceEvent::SessionUpserted(summary("s2")),
            &target
        ));
        assert!(event_matches(
            &SourceEvent::SessionWithdrawn {
                native_id: target.clone()
            },
            &target
        ));
        assert!(event_matches(
            &SourceEvent::HistoryBatch {
                session: target.clone(),
                from: None,
                messages: vec![HistoryMessage {
                    origin_attempt: None,
                    authored_at_unix_ms: 0,
                    message_id: "m".into(),
                    delivery_id: None,
                    role: "user".into(),
                    text: "t".into(),
                    blocks: Vec::new(),
                }],
                cursor: HistoryCursor("c".into()),
            },
            &target
        ));
        assert!(!event_matches(
            &SourceEvent::HistoryReset {
                session: other.clone(),
                reason: "x".into()
            },
            &target
        ));
        assert!(event_matches(
            &SourceEvent::ApprovalRequested(approval("s1")),
            &target
        ));
        assert!(!event_matches(
            &SourceEvent::QuestionRequested(question("s2")),
            &target
        ));
        assert!(event_matches(
            &SourceEvent::ApprovalResolved {
                native_id: "request:1".into()
            },
            &other
        ));
        assert!(event_matches(
            &SourceEvent::QuestionResolved {
                native_id: "request:2".into()
            },
            &other
        ));
        assert!(event_matches(
            &SourceEvent::QueueChanged {
                session: target.clone(),
                entries: vec![]
            },
            &target
        ));
        assert!(event_matches(
            &SourceEvent::Gap {
                scope: "s1".into(),
                reason: "x".into()
            },
            &target
        ));
        assert!(event_matches(
            &SourceEvent::Gap {
                scope: "codex".into(),
                reason: "x".into()
            },
            &target
        ));
        assert!(!event_matches(
            &SourceEvent::Gap {
                scope: "other".into(),
                reason: "x".into()
            },
            &target
        ));
        assert!(HistoryCursor("c".into()) == HistoryCursor("c".into()));
        assert_ne!(NativeTurnId("a".into()), NativeTurnId("b".into()));
    }

    struct PendingReader;

    #[async_trait]
    impl crate::transport::JsonReader for PendingReader {
        async fn read(
            &mut self,
        ) -> Result<Option<serde_json::Value>, crate::transport::TransportError> {
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    struct CollectingWriter {
        sender: mpsc::UnboundedSender<serde_json::Value>,
    }

    #[async_trait]
    impl crate::transport::JsonWriter for CollectingWriter {
        async fn write(
            &mut self,
            value: serde_json::Value,
        ) -> Result<(), crate::transport::TransportError> {
            let _ = self.sender.send(value);
            Ok(())
        }

        async fn close(&mut self) {}
    }

    struct FailingWriter;

    #[async_trait]
    impl crate::transport::JsonWriter for FailingWriter {
        async fn write(
            &mut self,
            _value: serde_json::Value,
        ) -> Result<(), crate::transport::TransportError> {
            Err(crate::transport::TransportError::Closed)
        }

        async fn close(&mut self) {}
    }

    struct ChannelReader {
        receiver: mpsc::UnboundedReceiver<serde_json::Value>,
    }

    #[async_trait]
    impl crate::transport::JsonReader for ChannelReader {
        async fn read(
            &mut self,
        ) -> Result<Option<serde_json::Value>, crate::transport::TransportError> {
            Ok(self.receiver.recv().await)
        }
    }

    fn test_connection(
        writer: Box<dyn crate::transport::JsonWriter>,
        reader: Box<dyn crate::transport::JsonReader>,
    ) -> Arc<CodexConnection> {
        let (rpc, requests) =
            crate::rpc::RpcClient::start(writer, reader, Duration::from_millis(200));
        CodexConnection::start(
            InstanceIdentity {
                product_key: "codex".into(),
                registration: "registration".into(),
                incarnation: "incarnation".into(),
                label: "test".into(),
                store: StoreKind::Isolated,
            },
            CapabilitySet::new(),
            rpc,
            requests,
            ScopeEvidence {
                store: StoreKind::Isolated,
                store_id: "store".into(),
                codex_home: PathBuf::from("/tmp"),
            },
            ConnectionConfig {
                approval_ttl: Duration::from_secs(60),
            },
            InitializeResult {
                codex_home: "/tmp".into(),
                user_agent: "test".into(),
                platform_family: "unix".into(),
                platform_os: "macos".into(),
            },
            None,
        )
    }

    #[tokio::test]
    async fn a_response_without_result_or_error_does_not_confirm_an_interrupt() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let (inbound, receiver) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(ChannelReader { receiver }),
        );
        // The interrupt's write preflight resumes the thread first; answer that
        // resume so the interrupt itself is the frame under test.
        cached_thread(&connection, "s1", "idle", true, None).await;
        let responder = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                // A malformed success envelope: `id` with neither `result` nor
                // `error`. The pinned Codex protocol requires one of them.
                let response = serde_json::json!({"id": frame["id"]});
                if inbound.send(response).is_err() {
                    break;
                }
            }
        });
        let outcome = connection
            .execute(NativeCommand::Interrupt {
                session: NativeSessionId("s1".into()),
                turn: Some(NativeTurnId("turn-1".into())),
            })
            .await
            .unwrap();
        assert!(
            outcome.is_unknown(),
            "a response without result or error must not confirm the interrupt: {outcome:?}"
        );
        responder.abort();
    }

    #[tokio::test]
    async fn write_resolution_maps_a_lost_write_to_an_unknown_outcome() {
        let connection = test_connection(Box::new(FailingWriter), Box::new(PendingReader));
        assert_eq!(connection.identity().registration, "registration");
        assert!(connection.capabilities().is_empty());
        let outcome = connection
            .write_resolution(ResolveAction::Write {
                json_id: JsonId::Number(1),
                result: serde_json::json!({"decision": "accept"}),
                receipt: "approval:a".into(),
            })
            .await;
        assert!(matches!(
            outcome,
            ExecutionOutcome::Unknown { detail } if detail.contains("not written")
        ));
    }

    #[tokio::test]
    async fn write_resolution_confirms_after_the_native_write() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(PendingReader),
        );
        let outcome = connection
            .write_resolution(ResolveAction::Write {
                json_id: JsonId::Text("r".into()),
                result: serde_json::json!({"decision": "decline"}),
                receipt: "approval:b".into(),
            })
            .await;
        assert!(matches!(
            outcome,
            ExecutionOutcome::Confirmed(receipt) if receipt.native_receipt == "approval:b"
        ));
        let frame = frames.recv().await.unwrap();
        assert_eq!(frame["id"], serde_json::json!("r"));
        assert_eq!(frame["result"]["decision"], serde_json::json!("decline"));
    }

    #[test]
    fn failures_map_to_transport_errors_and_native_rejects() {
        let timeout = failure_to_error(crate::rpc::RpcFailure {
            kind: crate::rpc::FailureKind::Timeout,
            detail: "late".into(),
        });
        assert!(matches!(timeout, AdapterError::Transport(detail) if detail == "timeout: late"));
        let transport = failure_to_error(crate::rpc::RpcFailure {
            kind: crate::rpc::FailureKind::Transport,
            detail: "lost".into(),
        });
        assert!(
            matches!(transport, AdapterError::Transport(detail) if detail == "transport: lost")
        );
        let not_sent = failure_to_error(crate::rpc::RpcFailure {
            kind: crate::rpc::FailureKind::NotSent,
            detail: "dead".into(),
        });
        assert!(matches!(not_sent, AdapterError::Transport(detail) if detail == "not sent: dead"));
        assert!(matches!(
            mutation_failure(
                crate::rpc::RpcFailure {
                    kind: crate::rpc::FailureKind::NotSent,
                    detail: "dead".into(),
                },
                "must not be used"
            ),
            ExecutionOutcome::Rejected {
                code: RejectCode::Internal,
                ..
            }
        ));
        assert!(matches!(
            mutation_failure(
                crate::rpc::RpcFailure {
                    kind: crate::rpc::FailureKind::Transport,
                    detail: "lost".into(),
                },
                "dispatched"
            ),
            ExecutionOutcome::Unknown { detail } if detail == "dispatched"
        ));

        let unsupported = rpc_reject_to_error(crate::protocol::RpcError {
            code: -1,
            message: "requires experimentalApi".into(),
            data: None,
        });
        assert!(matches!(unsupported, AdapterError::Unsupported));
        let not_found = rpc_reject_to_error(crate::protocol::RpcError {
            code: -1,
            message: "thread not found".into(),
            data: None,
        });
        assert!(
            matches!(not_found, AdapterError::Protocol(detail) if detail == "thread not found")
        );
        let removed = history_reject_to_error(crate::protocol::RpcError {
            code: -1,
            message: "invalid thread id: thr-1".into(),
            data: None,
        });
        assert!(matches!(
            removed,
            AdapterError::Rejected(RejectCode::NotFound)
        ));
        let failed = history_reject_to_error(crate::protocol::RpcError {
            code: -1,
            message: "temporary history read failure".into(),
            data: None,
        });
        assert!(matches!(failed, AdapterError::Protocol(_)));
        let internal = rpc_reject_to_error(crate::protocol::RpcError {
            code: -1,
            message: "unsupported model".into(),
            data: None,
        });
        assert!(
            matches!(internal, AdapterError::Protocol(detail) if detail.contains("unsupported model"))
        );
    }

    #[tokio::test]
    async fn live_turn_and_thread_status_notifications_update_summary_running() {
        let connection = test_connection(Box::new(FailingWriter), Box::new(PendingReader));
        let mut events = connection.state.events.subscribe();
        {
            let mut threads = connection.state.threads.lock().await;
            let mut s = summary("t-1");
            s.running = false;
            threads.insert(
                "t-1".into(),
                ThreadMeta {
                    summary: s,
                    status: "idle".into(),
                    active_turn: None,
                    indexed: true,
                    model: None,
                    effort: None,
                    resumed: false,
                },
            );
        }

        // Receiving turn/started must flip summary.running to true.
        connection
            .on_notification(crate::rpc::Notification {
                method: notification::TURN_STARTED.into(),
                params: serde_json::json!({
                    "threadId": "t-1",
                    "turn": { "id": "turn-1", "status": "inProgress", "items": [] }
                }),
            })
            .await;
        let mut upserted_running = None;
        while let Ok(event) = events.try_recv() {
            if let SourceEvent::SessionUpserted(summary) = event {
                upserted_running = Some(summary.running);
            }
        }
        assert_eq!(
            upserted_running,
            Some(true),
            "turn/started must emit SessionUpserted with running=true"
        );

        // Receiving thread/status/changed to idle must flip summary.running back to false.
        connection
            .on_notification(crate::rpc::Notification {
                method: notification::THREAD_STATUS_CHANGED.into(),
                params: serde_json::json!({
                    "threadId": "t-1",
                    "status": { "type": "idle" }
                }),
            })
            .await;
        let mut upserted_idle = None;
        while let Ok(event) = events.try_recv() {
            if let SourceEvent::SessionUpserted(summary) = event {
                upserted_idle = Some(summary.running);
            }
        }
        assert_eq!(
            upserted_idle,
            Some(false),
            "thread/status/changed(idle) must emit SessionUpserted with running=false"
        );
    }

    #[test]
    fn codex_tool_items_project_file_change_mcp_and_web_search() {
        let file_item: NativeItem = serde_json::from_value(serde_json::json!({
            "type": "fileChange",
            "id": "fc-1",
            "status": "completed",
            "changes": [
                {"path": "src/lib.rs", "kind": "update", "diff": "SECRET_DIFF_BODY"},
                {"path": "src/new.rs", "kind": {"type": "add"}}
            ]
        }))
        .unwrap();
        let (started_id, started) = tool_started_activity(&file_item).expect("started fileChange");
        assert_eq!(started_id, "fc-1");
        assert_eq!(started.name, "fileChange");
        assert_eq!(started.summary.as_deref(), Some("src/lib.rs (+1)"));

        let message = item_to_message(&file_item).expect("fileChange message");
        assert_eq!(message.role, "tool");
        assert!(!message.text.contains("SECRET_DIFF_BODY"));
        assert!(message.text.contains("update: src/lib.rs"));
        assert!(message.text.contains("add: src/new.rs"));
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &message.blocks[0] else {
            panic!("expected ToolActivity");
        };
        assert_eq!(activity.outcome, whalerein_hub::ToolOutcome::Succeeded);

        let mcp_ok: NativeItem = serde_json::from_value(serde_json::json!({
            "type": "mcpToolCall",
            "id": "mcp-1",
            "server": "docs",
            "tool": "lookup",
            "status": "completed",
            "arguments": {"query": "tokio", "api_key": "secret"},
            "result": {"content": [{"type": "text", "text": "found entry"}]}
        }))
        .unwrap();
        let (_, started_mcp) = tool_started_activity(&mcp_ok).expect("started mcp");
        assert_eq!(started_mcp.name, "mcp:docs/lookup");
        assert_eq!(started_mcp.summary.as_deref(), Some("tokio"));
        let mcp_msg = item_to_message(&mcp_ok).expect("mcp message");
        assert_eq!(mcp_msg.text, "found entry");
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &mcp_msg.blocks[0] else {
            panic!("expected ToolActivity");
        };
        assert_eq!(activity.outcome, whalerein_hub::ToolOutcome::Succeeded);

        let mcp_err: NativeItem = serde_json::from_value(serde_json::json!({
            "type": "mcpToolCall",
            "id": "mcp-2",
            "server": "",
            "tool": "ping",
            "status": "failed",
            "error": {"message": "timeout"}
        }))
        .unwrap();
        let err_msg = item_to_message(&mcp_err).expect("mcp err message");
        assert_eq!(err_msg.text, "timeout");
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &err_msg.blocks[0] else {
            panic!("expected ToolActivity");
        };
        assert_eq!(activity.name, "mcp:ping");
        assert_eq!(activity.outcome, whalerein_hub::ToolOutcome::Failed);

        let web_item: NativeItem = serde_json::from_value(serde_json::json!({
            "type": "webSearch",
            "id": "web-1",
            "query": "whalerein protocol"
        }))
        .unwrap();
        let (_, started_web) = tool_started_activity(&web_item).expect("started web");
        assert_eq!(started_web.name, "webSearch");
        assert_eq!(started_web.summary.as_deref(), Some("whalerein protocol"));
        let web_msg = item_to_message(&web_item).expect("web message");
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &web_msg.blocks[0] else {
            panic!("expected ToolActivity");
        };
        assert_eq!(activity.outcome, whalerein_hub::ToolOutcome::Succeeded);
        assert_eq!(web_msg.text, "whalerein protocol");

        // Exercise truncation and fallback branches cleanly.
        assert_eq!(mcp_tool_name("srv", ""), "mcp:srv");
        assert_eq!(mcp_tool_name("", ""), "mcpToolCall");
        assert_eq!(
            mcp_tool_outcome(McpToolCallStatus::InProgress),
            whalerein_hub::ToolOutcome::Unknown
        );
        assert!(bound_tool_text("hello世界", 7).ends_with('…'));
        assert_eq!(
            mcp_result_text(None, Some(&serde_json::json!("raw"))),
            "raw"
        );
        assert_eq!(
            mcp_result_text(None, Some(&serde_json::json!({"ok": true}))),
            r#"{"ok":true}"#
        );
        assert_eq!(
            mcp_result_text(Some(&serde_json::json!({"code": 500})), None),
            r#"{"code":500}"#
        );
        let many: Vec<FileChangeEntry> = (0..55)
            .map(|i| FileChangeEntry {
                path: format!("f{i}.rs"),
                kind: serde_json::Value::Null,
            })
            .collect();
        assert!(file_change_result_text(&many).contains("(+5 more files)"));
    }

    #[tokio::test]
    async fn watch_activity_streams_connection_wide_events_without_resuming_threads() {
        let no_watch = test_connection(Box::new(FailingWriter), Box::new(PendingReader));
        assert!(matches!(
            no_watch.watch_activity().await,
            Err(AdapterError::Unsupported)
        ));

        let (rpc, requests) = crate::rpc::RpcClient::start(
            Box::new(FailingWriter),
            Box::new(PendingReader),
            Duration::from_millis(200),
        );
        let connection = CodexConnection::start(
            InstanceIdentity {
                product_key: "codex".into(),
                registration: "registration".into(),
                incarnation: "incarnation".into(),
                label: "test".into(),
                store: StoreKind::Isolated,
            },
            [crate::types::OperationKind::Watch].into_iter().collect(),
            rpc,
            requests,
            ScopeEvidence {
                store: StoreKind::Isolated,
                store_id: "store".into(),
                codex_home: PathBuf::from("/tmp"),
            },
            ConnectionConfig {
                approval_ttl: Duration::from_secs(60),
            },
            InitializeResult {
                codex_home: "/tmp".into(),
                user_agent: "test".into(),
                platform_family: "unix".into(),
                platform_os: "macos".into(),
            },
            None,
        );
        assert!(!connection.is_closed());
        let mut activity = connection
            .watch_activity()
            .await
            .expect("Codex must provide an O(1) connection-wide activity stream");

        let session = NativeSessionId("thread-1".into());
        connection.publish(SourceEvent::RunPhaseChanged {
            session: session.clone(),
            running: true,
        });
        assert_eq!(
            activity.recv().await,
            Some(whalerein_hub::ActivityEvent::RunPhaseChanged {
                session: session.clone(),
                running: true,
            })
        );

        connection.publish(SourceEvent::Live {
            session: session.clone(),
            attempt: "turn-1".into(),
            update: crate::LiveUpdate::Delta {
                block_id: "b1".into(),
                kind: crate::LiveBlockKind::Text,
                text: "ignored delta".into(),
            },
        });
        connection.publish(SourceEvent::Live {
            session: session.clone(),
            attempt: "turn-1".into(),
            update: crate::LiveUpdate::Ended {
                committed: true,
                committed_seq: None,
            },
        });
        assert_eq!(
            activity.recv().await,
            Some(whalerein_hub::ActivityEvent::TurnEnded {
                session: session.clone(),
                committed: true,
            })
        );

        connection.publish(SourceEvent::ApprovalResolved {
            native_id: "appr-1".into(),
        });
        assert_eq!(
            activity.recv().await,
            Some(whalerein_hub::ActivityEvent::AttentionChangedAll)
        );

        connection.publish(SourceEvent::QuestionsChanged {
            session: session.clone(),
        });
        assert_eq!(
            activity.recv().await,
            Some(whalerein_hub::ActivityEvent::AttentionChanged {
                session: session.clone(),
            })
        );

        connection.publish(SourceEvent::SessionWithdrawn {
            native_id: session.clone(),
        });
        assert_eq!(
            activity.recv().await,
            Some(whalerein_hub::ActivityEvent::SessionWithdrawn {
                session: session.clone(),
            })
        );

        connection.publish(SourceEvent::Gap {
            scope: "codex".into(),
            reason: "lagged".into(),
        });
        assert_eq!(
            activity.recv().await,
            Some(whalerein_hub::ActivityEvent::Gap {
                reason: "lagged".into(),
            })
        );

        connection.rpc.close();
        assert!(connection.is_closed());
        assert_eq!(activity.recv().await, None);
        assert!(matches!(
            connection.watch_activity().await,
            Err(AdapterError::Transport(_))
        ));
    }

    #[tokio::test]
    async fn read_wait_state_reads_cache_without_resuming_threads() {
        let connection = test_connection(Box::new(FailingWriter), Box::new(PendingReader));
        cached_thread(&connection, "thread-idle", "idle", false, None).await;
        cached_thread(&connection, "thread-active", "active", false, Some("t1")).await;

        // Cached threads answer without any RPC (FailingWriter would fail if
        // thread/resume or thread/read were attempted).
        let idle = connection
            .read_wait_state(&NativeSessionId("thread-idle".into()))
            .await
            .expect("cached idle thread");
        assert!(idle.active);
        assert!(!idle.running);
        assert!(!idle.queue_available);
        assert!(idle.pending_input.is_empty());

        let active = connection
            .read_wait_state(&NativeSessionId("thread-active".into()))
            .await
            .expect("cached active thread");
        assert!(active.active);
        assert!(active.running);
        assert!(active.pending_input.is_empty());

        // Pending approval/question entries are reflected in pending_input.
        connection
            .state
            .approvals
            .insert(
                ApprovalRequest {
                    native_id: "appr-1".into(),
                    session: NativeSessionId("thread-active".into()),
                    turn: Some(NativeTurnId("t1".into())),
                    tool_name: "commandExecution".into(),
                    call_id: "c1".into(),
                    reason: "run".into(),
                    version: 1,
                    expires_at_unix_ms: now_unix_ms() + 60_000,
                    native_guard: "g1".into(),
                },
                JsonId::Number(1),
            )
            .await;
        let waiting = connection
            .read_wait_state(&NativeSessionId("thread-active".into()))
            .await
            .expect("waiting thread");
        assert_eq!(waiting.pending_input, vec![crate::WaitInput::Approval]);

        // Once the RPC transport closes, cached threads must not be reported as live.
        connection.rpc.close();
        assert!(matches!(
            connection
                .read_wait_state(&NativeSessionId("thread-active".into()))
                .await,
            Err(AdapterError::Transport(_))
        ));
    }

    async fn cached_thread(
        connection: &Arc<CodexConnection>,
        id: &str,
        status: &str,
        resumed: bool,
        active_turn: Option<&str>,
    ) {
        let mut threads = connection.state.threads.lock().await;
        let mut summary = summary(id);
        summary.running = status == "active";
        threads.insert(
            id.into(),
            ThreadMeta {
                summary,
                indexed: true,
                status: status.into(),
                active_turn: active_turn.map(str::to_owned),
                model: None,
                effort: None,
                resumed,
            },
        );
    }

    #[tokio::test]
    async fn create_session_rejects_workspace_and_preferred_session_without_dispatch() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let (inbound, receiver) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(ChannelReader { receiver }),
        );
        let request = whalerein_hub::CreateRequest {
            request_id: "create".into(),
            preferred_session: None,
            cwd: Some("/tmp/project".into()),
            workspace: Some("workspace-1".into()),
            preset: None,
        };
        assert!(matches!(
            connection.create_session(request).await,
            Err(AdapterError::Rejected(RejectCode::Unsupported))
        ));
        assert!(
            frames.try_recv().is_err(),
            "workspace rejection must not dispatch"
        );

        let preferred = whalerein_hub::CreateRequest {
            request_id: "create".into(),
            preferred_session: Some(NativeSessionId("thread".into())),
            cwd: None,
            workspace: None,
            preset: None,
        };
        assert!(matches!(
            connection.create_session(preferred).await,
            Err(AdapterError::Unsupported)
        ));

        // An empty workspace is absence, not a request to place the thread.
        let blank = whalerein_hub::CreateRequest {
            request_id: "create".into(),
            preferred_session: None,
            cwd: None,
            workspace: Some("  ".into()),
            preset: None,
        };
        let create = tokio::spawn({
            let connection = Arc::clone(&connection);
            async move { connection.create_session(blank).await }
        });
        let frame = frames.recv().await.expect("thread/start frame");
        assert_eq!(frame["method"], method::THREAD_START);
        assert!(frame["params"].get("cwd").is_none());
        inbound
            .send(json!({
                "id": frame["id"],
                "result": {"thread": {"id": "thread-created", "preview": "hello"}},
            }))
            .unwrap();
        let created = create.await.unwrap().expect("created session");
        assert_eq!(created.native_id.0, "thread-created");
        assert_eq!(created.title, "hello");
    }

    #[tokio::test]
    async fn send_resumes_the_thread_before_dispatching() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(PendingReader),
        );
        let send = tokio::spawn({
            let connection = Arc::clone(&connection);
            async move {
                connection
                    .execute(NativeCommand::Send {
                        request_id: "send-1".into(),
                        session: NativeSessionId("thread".into()),
                        input: TurnInput::Text("hello".into()),
                    })
                    .await
            }
        });
        let resume = frames.recv().await.expect("resume frame");
        assert_eq!(resume["method"], method::THREAD_RESUME);
        assert_eq!(resume["params"]["threadId"], "thread");
        assert_eq!(resume["params"]["excludeTurns"], true);
        // The resume never completes; the bounded request timeout is a
        // pre-dispatch failure, so the send is a definite rejection rather than
        // an uncertain native outcome.
        assert!(matches!(
            send.await.unwrap().unwrap(),
            ExecutionOutcome::Rejected {
                code: RejectCode::Internal,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn send_rejects_a_thread_with_an_active_turn_without_dispatching() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(PendingReader),
        );
        cached_thread(&connection, "thread", "active", true, Some("turn-1")).await;
        let outcome = connection
            .execute(NativeCommand::Send {
                request_id: "send-1".into(),
                session: NativeSessionId("thread".into()),
                input: TurnInput::Text("hello".into()),
            })
            .await
            .unwrap();
        assert!(
            matches!(
                outcome,
                ExecutionOutcome::Rejected {
                    code: RejectCode::Busy,
                    ..
                }
            ),
            "an active turn must reject the send as Busy: {outcome:?}"
        );
        assert!(frames.try_recv().is_err(), "a busy send must not dispatch");
    }

    #[tokio::test]
    async fn content_send_maps_images_and_rejects_unproven_parts() {
        use whalerein_hub::{DeliveryMode, InputImage, RemotePathKind, RemotePathRef, StagedFile};

        let (sender, mut frames) = mpsc::unbounded_channel();
        let (inbound, receiver) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(ChannelReader { receiver }),
        );
        let dispatched = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = std::sync::Arc::clone(&dispatched);
        let responder = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                let method = frame["method"].as_str().unwrap_or_default().to_string();
                let response = if method == method::THREAD_RESUME {
                    json!({"id": frame["id"], "result": {"thread": {"id": "thread"}}})
                } else if method == method::TURN_START {
                    captured.lock().unwrap().push(frame.clone());
                    json!({"id": frame["id"], "result": {"turn": {"id": "turn-1"}}})
                } else {
                    json!({"id": frame["id"], "result": {}})
                };
                if inbound.send(response).is_err() {
                    break;
                }
            }
        });
        let text_and_image = NativeCommand::Send {
            request_id: "content-1".into(),
            session: NativeSessionId("thread".into()),
            input: TurnInput::Content {
                text: "look".into(),
                images: vec![InputImage {
                    media_type: "image/png".into(),
                    name: "shot.png".into(),
                    data: b"abc".to_vec(),
                }],
                files: Vec::new(),
                remote_refs: Vec::new(),
                mode: DeliveryMode::EnqueueAfterRun,
            },
        };
        let outcome = connection.execute(text_and_image).await.unwrap();
        assert!(outcome.is_confirmed(), "content send: {outcome:?}");
        let frames = dispatched.lock().unwrap().clone();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0]["params"]["input"],
            json!([
                {"type": "text", "text": "look"},
                {"type": "image", "url": "data:image/png;base64,YWJj"}
            ])
        );
        responder.abort();

        // A staged file or a remote path has no proven native shape: the whole
        // submission is a definite rejection and nothing is dispatched.
        for (files, remote_refs) in [
            (
                vec![StagedFile {
                    path: "/tmp/staging/report.pdf".into(),
                    media_type: "application/pdf".into(),
                    name: "report.pdf".into(),
                }],
                Vec::new(),
            ),
            (
                Vec::new(),
                vec![RemotePathRef {
                    path: "/tmp/src/main.rs".into(),
                    kind: RemotePathKind::File,
                }],
            ),
        ] {
            let (sender, mut frames) = mpsc::unbounded_channel();
            let connection = test_connection(
                Box::new(CollectingWriter { sender }),
                Box::new(PendingReader),
            );
            let send = NativeCommand::Send {
                request_id: "content-2".into(),
                session: NativeSessionId("thread".into()),
                input: TurnInput::Content {
                    text: "summarize".into(),
                    images: Vec::new(),
                    files,
                    remote_refs,
                    mode: DeliveryMode::EnqueueAfterRun,
                },
            };
            assert!(
                matches!(
                    connection.execute(send).await.unwrap(),
                    ExecutionOutcome::Rejected {
                        code: RejectCode::Unsupported,
                        ..
                    }
                ),
                "an unproven content part must be a definite rejection"
            );
            assert!(
                frames.try_recv().is_err(),
                "a rejected content part must not dispatch"
            );
        }
    }

    #[tokio::test]
    async fn committed_agent_messages_carry_the_live_attempt() {
        let connection = test_connection(Box::new(FailingWriter), Box::new(PendingReader));
        let mut events = connection.state.events.subscribe();
        connection
            .on_notification(crate::rpc::Notification {
                method: notification::ITEM_COMPLETED.into(),
                params: json!({
                    "threadId": "thread",
                    "turnId": "turn-9",
                    "item": {"type": "agentMessage", "id": "agent-1", "text": "final"},
                }),
            })
            .await;
        let mut committed = None;
        while let Ok(event) = events.try_recv() {
            if let SourceEvent::HistoryBatch { messages, .. } = event {
                committed = messages.into_iter().next();
            }
        }
        let committed = committed.expect("committed agent message");
        assert_eq!(committed.role, "assistant");
        assert_eq!(committed.origin_attempt.as_deref(), Some("turn-9"));

        // A user message is not a live attempt and stays unassociated.
        connection
            .on_notification(crate::rpc::Notification {
                method: notification::ITEM_COMPLETED.into(),
                params: json!({
                    "threadId": "thread",
                    "turnId": "turn-9",
                    "item": {
                        "type": "userMessage",
                        "id": "user-1",
                        "content": [{"type": "text", "text": "hi"}],
                    },
                }),
            })
            .await;
        let mut user = None;
        while let Ok(event) = events.try_recv() {
            if let SourceEvent::HistoryBatch { messages, .. } = event {
                user = messages.into_iter().next();
            }
        }
        assert_eq!(user.expect("user message").origin_attempt, None);
    }

    #[tokio::test]
    async fn plan_and_reasoning_items_do_not_claim_the_live_attempt() {
        let connection = test_connection(Box::new(FailingWriter), Box::new(PendingReader));
        let mut events = connection.state.events.subscribe();
        for (id, item) in [
            (
                "plan-1",
                json!({"type": "plan", "id": "plan-1", "text": "step one"}),
            ),
            (
                "reason-1",
                json!({"type": "reasoning", "id": "reason-1", "summary": ["thinking"]}),
            ),
        ] {
            connection
                .on_notification(crate::rpc::Notification {
                    method: notification::ITEM_COMPLETED.into(),
                    params: json!({
                        "threadId": "thread",
                        "turnId": "turn-9",
                        "item": item,
                    }),
                })
                .await;
            let mut committed = None;
            while let Ok(event) = events.try_recv() {
                if let SourceEvent::HistoryBatch { messages, .. } = event {
                    committed = messages.into_iter().next();
                }
            }
            let committed = committed.unwrap_or_else(|| panic!("{id} should emit a history batch"));
            assert_eq!(committed.role, "assistant");
            assert_eq!(
                committed.origin_attempt, None,
                "{id} must not settle the live agentMessage attempt"
            );
        }

        // A reasoning item with no summary is not a message and must not be
        // resurrected by the later turn/completed replay.
        connection
            .on_notification(crate::rpc::Notification {
                method: notification::ITEM_COMPLETED.into(),
                params: json!({
                    "threadId": "thread",
                    "turnId": "turn-9",
                    "item": {"type": "reasoning", "id": "reason-empty", "summary": []},
                }),
            })
            .await;
        assert!(
            events.try_recv().is_err(),
            "an empty reasoning item must not emit a committed message"
        );
    }

    /// Both transports synthesize `-32000 "Codex reply exceeds frame limit"`
    /// only after the native reply arrived, so the native request executed and
    /// its reply was too large to decode. For an executed mutation that must
    /// stay `Unknown` (retry-safe), never a definite `Rejected` as if the
    /// native side refused it. This pins the WebSocket synthetic error path;
    /// stdio produces the same synthetic RPC error through `LineReader`.
    #[tokio::test]
    async fn oversized_fork_reply_is_unknown_not_rejected() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let (inbound, receiver) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(ChannelReader { receiver }),
        );
        cached_thread(&connection, "s1", "idle", true, None).await;
        let responder = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                assert_eq!(
                    frame["method"],
                    method::THREAD_FORK,
                    "only thread/fork is dispatched for a cached idle thread: {frame}"
                );
                let response = serde_json::json!({
                    "id": frame["id"],
                    "error": {
                        "code": -32000,
                        "message": "Codex reply exceeds frame limit",
                    },
                });
                if inbound.send(response).is_err() {
                    break;
                }
            }
        });
        let outcome = connection
            .execute(NativeCommand::Fork {
                session: NativeSessionId("s1".into()),
                from_turn: None,
            })
            .await
            .unwrap();
        assert!(
            outcome.is_unknown(),
            "an oversized fork reply means the native fork may have executed; it must be Unknown, got {outcome:?}"
        );
        responder.abort();
    }

    #[tokio::test]
    async fn oversized_turn_start_reply_is_unknown_not_rejected() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let (inbound, receiver) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(ChannelReader { receiver }),
        );
        cached_thread(&connection, "s1", "idle", true, None).await;
        let responder = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                assert_eq!(frame["method"], method::TURN_START, "{frame}");
                if inbound
                    .send(serde_json::json!({
                        "id": frame["id"],
                        "error": {
                            "code": -32000,
                            "message": "Codex reply exceeds frame limit",
                        },
                    }))
                    .is_err()
                {
                    break;
                }
            }
        });
        let outcome = connection
            .execute(NativeCommand::Send {
                request_id: "send-oversize".into(),
                session: NativeSessionId("s1".into()),
                input: TurnInput::Text("hello".into()),
            })
            .await
            .unwrap();
        assert!(
            outcome.is_unknown(),
            "an oversized turn/start reply means the native turn may have started; it must be Unknown, got {outcome:?}"
        );
        responder.abort();
    }

    #[tokio::test]
    async fn oversized_interrupt_reply_is_unknown_not_rejected() {
        let (sender, mut frames) = mpsc::unbounded_channel();
        let (inbound, receiver) = mpsc::unbounded_channel();
        let connection = test_connection(
            Box::new(CollectingWriter { sender }),
            Box::new(ChannelReader { receiver }),
        );
        cached_thread(&connection, "s1", "active", true, Some("turn-1")).await;
        let responder = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                assert_eq!(frame["method"], method::TURN_INTERRUPT, "{frame}");
                if inbound
                    .send(serde_json::json!({
                        "id": frame["id"],
                        "error": {
                            "code": -32000,
                            "message": "Codex reply exceeds frame limit",
                        },
                    }))
                    .is_err()
                {
                    break;
                }
            }
        });
        let outcome = connection
            .execute(NativeCommand::Interrupt {
                session: NativeSessionId("s1".into()),
                turn: Some(NativeTurnId("turn-1".into())),
            })
            .await
            .unwrap();
        assert!(
            outcome.is_unknown(),
            "an oversized turn/interrupt reply means the native interrupt may have executed; it must be Unknown, got {outcome:?}"
        );
        responder.abort();
    }

    #[test]
    fn only_the_synthetic_oversize_error_is_uncertain_for_mutations() {
        let oversize = crate::protocol::RpcError {
            code: -32000,
            message: "Codex reply exceeds frame limit".into(),
            data: None,
        };
        assert!(matches!(
            mutation_rpc_error(oversize, "dispatched"),
            ExecutionOutcome::Unknown { detail } if detail == "dispatched"
        ));
        // A genuine native rejection with the same code but different wording
        // stays a definite rejection; only the locally synthesized marker is
        // proof that the native reply arrived but was discarded.
        let native_reject = crate::protocol::RpcError {
            code: -32000,
            message: "native request failed".into(),
            data: None,
        };
        assert!(matches!(
            mutation_rpc_error(native_reject, "dispatched"),
            ExecutionOutcome::Rejected {
                code: RejectCode::Internal,
                ..
            }
        ));
    }
}
