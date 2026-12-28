//! Fake Codex App Server used by the connector's integration tests.
//!
//! One [`FakeDispatcher`] models the subset of the pinned 0.130.0 schema that
//! the adapter exercises: initialize, accounts, threads, turns, items, models,
//! native approvals and native user-input questions. Two transports share it:
//!
//! - [`FakeServer`]: an in-process server over a temporary Unix socket
//!   (WebSocket text frames). It can broadcast a server request to several
//!   clients, hold a turn open, and be restarted against the same store.
//! - [`fake_local_binary`]: a shell wrapper that re-executes an ignored test as
//!   a newline-delimited-JSON App Server on stdin/stdout, for the adapter's
//!   default lazy `stdio://` launch path.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone)]
pub struct FakeTurn {
    pub id: String,
    pub status: String,
    pub items: Vec<Value>,
    pub started_at: i64,
    pub completed_at: Option<i64>,
}

impl FakeTurn {
    fn to_value(&self, full: bool) -> Value {
        let items = Value::Array(self.items.clone());
        json!({
            "id": self.id,
            "items": items,
            "itemsView": if full { "full" } else { "summary" },
            "status": self.status,
            "error": null,
            "startedAt": self.started_at,
            "completedAt": self.completed_at,
            "durationMs": null,
        })
    }

    /// `thread/turns/list` returns the requested `itemsView`: `notLoaded`
    /// clears items, `summary` (the server default when omitted) keeps the
    /// first user message and final agent message, and `full` returns every
    /// persisted item.
    fn to_view(&self, view: &str) -> Value {
        let items = match view {
            "notLoaded" => Vec::new(),
            "summary" => {
                let first_user = self
                    .items
                    .iter()
                    .find(|item| item["type"].as_str() == Some("userMessage"));
                let final_agent = self
                    .items
                    .iter()
                    .rev()
                    .find(|item| item["type"].as_str() == Some("agentMessage"));
                match (first_user, final_agent) {
                    (Some(user), Some(agent)) if user["id"] != agent["id"] => {
                        vec![user.clone(), agent.clone()]
                    }
                    (Some(user), _) => vec![user.clone()],
                    (None, Some(agent)) => vec![agent.clone()],
                    (None, None) => Vec::new(),
                }
            }
            _ => self.items.clone(),
        };
        json!({
            "id": self.id,
            "items": items,
            "itemsView": match view {
                "notLoaded" | "summary" => view,
                _ => "full",
            },
            "status": self.status,
            "error": null,
            "startedAt": self.started_at,
            "completedAt": self.completed_at,
            "durationMs": null,
        })
    }
}

#[derive(Clone)]
pub struct FakeThread {
    pub id: String,
    pub session_id: String,
    pub cwd: String,
    pub path: String,
    pub preview: String,
    pub name: Option<String>,
    pub updated_at: i64,
    pub status: String,
    pub forked_from: Option<String>,
    pub turns: Vec<FakeTurn>,
    pub model: String,
    pub effort: Option<String>,
    pub materialized: bool,
    pub active_turn: Option<String>,
    pub source: String,
}

impl FakeThread {
    fn to_value(&self, include_turns: bool) -> Value {
        json!({
            "id": self.id,
            "sessionId": self.session_id,
            "forkedFromId": self.forked_from,
            "preview": self.preview,
            "ephemeral": false,
            "modelProvider": "openai",
            "createdAt": self.updated_at,
            "updatedAt": self.updated_at,
            "status": { "type": self.status },
            "path": self.path,
            "cwd": self.cwd,
            "cliVersion": "0.130.0",
            "source": self.source,
            "threadSource": null,
            "agentNickname": null,
            "agentRole": null,
            "gitInfo": null,
            "name": self.name,
            "turns": if include_turns {
                Value::Array(self.turns.iter().map(|turn| turn.to_value(true)).collect())
            } else {
                Value::Array(Vec::new())
            },
        })
    }
}

pub struct ModelDef {
    pub id: String,
    pub display_name: String,
    pub default_effort: String,
    pub efforts: Vec<&'static str>,
}

/// A per-method scripted deviation from the fake's normal behavior.
#[derive(Clone)]
pub enum Override {
    /// Return this successful result payload.
    Result(Value),
    /// Return this JSON-RPC error.
    Error(i64, String),
    /// Accept the request but never answer it.
    Silence,
    /// Hold the request for this duration before handling it normally.
    Delay(std::time::Duration),
}

pub struct FakeStore {
    pub home: PathBuf,
    pub threads: Mutex<Vec<FakeThread>>,
    pub models: Mutex<Vec<ModelDef>>,
    pub overrides: Mutex<HashMap<String, VecDeque<Override>>>,
    pub auto_complete: AtomicBool,
    pub reject_second_turn: AtomicBool,
    pub server_version: String,
    pub account_kind: String,
    pub account_email: Option<String>,
    pub next_thread: AtomicU64,
    pub next_turn: AtomicU64,
    pub next_item: AtomicU64,
    pub log: Mutex<Vec<String>>,
}

impl FakeStore {
    pub fn new(home: impl Into<PathBuf>) -> Arc<Self> {
        let models = vec![
            ModelDef {
                id: "model-a".into(),
                display_name: "Model A".into(),
                default_effort: "medium".into(),
                efforts: vec!["low", "medium", "high"],
            },
            ModelDef {
                id: "model-b".into(),
                display_name: "Model B".into(),
                default_effort: "high".into(),
                efforts: vec!["medium", "high", "xhigh"],
            },
            ModelDef {
                id: "model-c".into(),
                display_name: "Model C".into(),
                default_effort: "low".into(),
                efforts: vec!["low"],
            },
        ];
        Arc::new(Self {
            home: home.into(),
            threads: Mutex::new(Vec::new()),
            models: Mutex::new(models),
            overrides: Mutex::new(HashMap::new()),
            auto_complete: AtomicBool::new(true),
            reject_second_turn: AtomicBool::new(false),
            server_version: "0.130.0".into(),
            account_kind: "chatgpt".into(),
            account_email: Some("fixture@example.com".into()),
            next_thread: AtomicU64::new(1),
            next_turn: AtomicU64::new(1),
            next_item: AtomicU64::new(1),
            log: Mutex::new(Vec::new()),
        })
    }

    async fn log(&self, entry: impl Into<String>) {
        self.log.lock().await.push(entry.into());
    }

    /// Queue a scripted response for the next call of `method`.
    pub async fn override_method(&self, method: &str, value: Override) {
        self.overrides
            .lock()
            .await
            .entry(method.to_string())
            .or_default()
            .push_back(value);
    }

    async fn next_override(&self, method: &str) -> Option<Override> {
        let mut overrides = self.overrides.lock().await;
        let queue = overrides.get_mut(method)?;
        let value = queue.pop_front();
        if queue.is_empty() {
            overrides.remove(method);
        }
        value
    }

    pub async fn thread_ids(&self) -> Vec<String> {
        self.threads
            .lock()
            .await
            .iter()
            .map(|thread| thread.id.clone())
            .collect()
    }

    pub async fn thread(&self, id: &str) -> Option<FakeThread> {
        self.threads
            .lock()
            .await
            .iter()
            .find(|thread| thread.id == id)
            .cloned()
    }

    /// Seed a persisted thread that already has one completed turn. Used for
    /// reconnect/restart/history cases and for shared-store probes.
    pub async fn seed_thread(&self, cwd: &str, text: &str) -> String {
        let number = self.next_thread.fetch_add(1, Ordering::SeqCst);
        let id = format!("thr-{number:04}");
        let turn_id = format!("turn-{number:04}");
        let user_item = self.new_item("userMessage", text);
        let agent_item = self.new_item("agentMessage", &format!("answer to {text}"));
        let mut thread = FakeThread {
            id: id.clone(),
            session_id: id.clone(),
            cwd: cwd.into(),
            path: self.rollout_path(&id),
            preview: text.into(),
            name: None,
            updated_at: now_seconds(),
            status: "idle".into(),
            forked_from: None,
            turns: vec![FakeTurn {
                id: turn_id,
                status: "completed".into(),
                items: vec![user_item, agent_item],
                started_at: now_seconds(),
                completed_at: Some(now_seconds()),
            }],
            model: "model-a".into(),
            effort: Some("medium".into()),
            materialized: true,
            active_turn: None,
            source: "vscode".into(),
        };
        thread.updated_at = now_seconds();
        self.threads.lock().await.push(thread);
        id
    }

    /// Seed a thread whose rollout lives outside this store to exercise the
    /// shared-store scope proof.
    pub async fn seed_foreign_thread(&self, cwd: &str, text: &str) -> String {
        let id = self.seed_thread(cwd, text).await;
        let mut threads = self.threads.lock().await;
        if let Some(thread) = threads.iter_mut().find(|thread| thread.id == id) {
            thread.path = format!("/somewhere/else/{id}.jsonl");
        }
        id
    }

    /// Seed a persisted thread with no materialized rollout yet.
    pub async fn seed_empty_thread(&self, cwd: &str) -> String {
        let number = self.next_thread.fetch_add(1, Ordering::SeqCst);
        let id = format!("thr-{number:04}");
        self.threads.lock().await.push(FakeThread {
            id: id.clone(),
            session_id: id.clone(),
            cwd: cwd.into(),
            path: self.rollout_path(&id),
            preview: String::new(),
            name: None,
            updated_at: now_seconds(),
            status: "idle".into(),
            forked_from: None,
            turns: Vec::new(),
            model: "model-a".into(),
            effort: Some("medium".into()),
            materialized: false,
            active_turn: None,
            source: "vscode".into(),
        });
        id
    }

    /// Seed a thread with several completed turns.
    pub async fn seed_turns(&self, cwd: &str, turns: usize) -> String {
        let id = self.seed_thread(cwd, "first").await;
        let mut threads = self.threads.lock().await;
        if let Some(thread) = threads.iter_mut().find(|thread| thread.id == id) {
            for index in 1..turns {
                let user = self.new_item("userMessage", &format!("user {index}"));
                let agent = self.new_item("agentMessage", &format!("agent {index}"));
                thread.turns.push(FakeTurn {
                    id: format!("turn-extra-{index}"),
                    status: "completed".into(),
                    items: vec![user, agent],
                    started_at: now_seconds(),
                    completed_at: Some(now_seconds()),
                });
            }
            thread.preview = "first".into();
            thread.updated_at = now_seconds();
        }
        id
    }

    pub async fn log_entries(&self) -> Vec<String> {
        self.log.lock().await.clone()
    }

    /// Forget the method log so an assertion can name an exact request
    /// sequence for one command.
    pub async fn clear_log(&self) {
        self.log.lock().await.clear();
    }

    fn rollout_path(&self, id: &str) -> String {
        self.home
            .join("sessions")
            .join(format!("{id}.jsonl"))
            .to_string_lossy()
            .to_string()
    }

    fn new_item(&self, kind: &str, text: &str) -> Value {
        let id = format!("item-{}", self.next_item.fetch_add(1, Ordering::SeqCst));
        match kind {
            "userMessage" => json!({
                "type": "userMessage",
                "id": id,
                "content": [{"type": "text", "text": text, "text_elements": []}],
            }),
            "agentMessage" => json!({"type": "agentMessage", "id": id, "text": text}),
            "commandExecution" => json!({
                "type": "commandExecution",
                "id": id,
                "command": text,
                "commandActions": [],
                "cwd": self.home.to_string_lossy(),
                "status": "completed",
                "aggregatedOutput": "ok",
            }),
            _ => json!({"type": kind, "id": id}),
        }
    }
}

pub(crate) struct Client {
    id: u64,
    tx: mpsc::UnboundedSender<Value>,
}

struct PendingServerRequest {
    sender: oneshot::Sender<Value>,
    thread: String,
}

pub struct FakeServer {
    pub socket: PathBuf,
    pub store: Arc<FakeStore>,
    clients: Arc<Mutex<Vec<Client>>>,
    pending: Arc<Mutex<HashMap<i64, PendingServerRequest>>>,
    resolved: Arc<Mutex<HashSet<i64>>>,
    next_server_id: Arc<AtomicI64>,
    shutdown: Arc<Notify>,
    accept_task: tokio::task::JoinHandle<()>,
    next_client: Arc<AtomicU64>,
}

pub struct ServerCall {
    pub id: i64,
    receiver: oneshot::Receiver<Value>,
}

impl ServerCall {
    pub fn try_response(&mut self) -> Option<Value> {
        self.receiver.try_recv().ok()
    }

    pub async fn response(self) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.receiver)
            .await
            .expect("server request timed out")
            .expect("server request channel closed")
    }
}

impl FakeServer {
    pub async fn start(store: Arc<FakeStore>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        // Leak the temp directory for the duration of the test process; the
        // socket path must stay valid while the server runs.
        let path = directory.keep();
        let socket = path.join("fake-app-server.sock");
        Self::start_at(store, socket).await
    }

    pub async fn start_at(store: Arc<FakeStore>, socket: PathBuf) -> Self {
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).expect("bind fake server socket");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let clients: Arc<Mutex<Vec<Client>>> = Arc::new(Mutex::new(Vec::new()));
        let pending: Arc<Mutex<HashMap<i64, PendingServerRequest>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let resolved = Arc::new(Mutex::new(HashSet::new()));
        let next_server_id = Arc::new(AtomicI64::new(1000));
        let shutdown = Arc::new(Notify::new());
        let next_client = Arc::new(AtomicU64::new(1));

        let accept_store = Arc::clone(&store);
        let accept_clients = Arc::clone(&clients);
        let accept_pending = Arc::clone(&pending);
        let accept_shutdown = Arc::clone(&shutdown);
        let accept_next_client = Arc::clone(&next_client);
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_shutdown.notified() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let client_id = accept_next_client.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(spawn_client(
                            stream,
                            client_id,
                            Arc::clone(&accept_store),
                            Arc::clone(&accept_clients),
                            Arc::clone(&accept_pending),
                            Arc::clone(&accept_shutdown),
                        ));
                    }
                }
            }
        });

        Self {
            socket,
            store,
            clients,
            pending,
            resolved,
            next_server_id,
            shutdown,
            accept_task,
            next_client,
        }
    }

    pub async fn shutdown(self) {
        self.shutdown.notify_waiters();
        self.accept_task.abort();
        let _ = std::fs::remove_file(&self.socket);
    }

    pub async fn client_count(&self) -> usize {
        self.clients.lock().await.len()
    }

    pub async fn disconnect_all(&self) {
        self.clients.lock().await.clear();
    }

    /// Send a close frame to every client and forget them. Unlike
    /// `disconnect_all` this makes the peer observe a clean close.
    pub async fn force_disconnect(&self) {
        {
            let clients = self.clients.lock().await;
            for client in clients.iter() {
                let _ = client.tx.send(json!({"__test": "close"}));
            }
        }
        self.clients.lock().await.clear();
    }

    async fn broadcast(&self, value: Value) {
        let clients = self.clients.lock().await;
        for client in clients.iter() {
            let _ = client.tx.send(value.clone());
        }
    }

    /// Broadcast an arbitrary notification frame to every connected client.
    pub async fn notify(&self, value: Value) {
        self.broadcast(value).await;
    }

    /// Send a server-initiated request with caller supplied params and capture
    /// whatever response the client writes.
    pub async fn request_raw(&self, method: &str, params: Value) -> ServerCall {
        let id = self.next_server_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            id,
            PendingServerRequest {
                sender: tx,
                thread: String::new(),
            },
        );
        self.broadcast(json!({"id": id, "method": method, "params": params}))
            .await;
        ServerCall { id, receiver: rx }
    }

    async fn broadcast_except(&self, skip: u64, value: Value) {
        let clients = self.clients.lock().await;
        for client in clients.iter() {
            if client.id != skip {
                let _ = client.tx.send(value.clone());
            }
        }
    }

    /// Send a native approval request to every connected client (the pinned
    /// server broadcasts server-initiated requests to all clients).
    pub async fn request_approval(
        &self,
        thread: &str,
        turn: &str,
        item: &str,
        server_id: Option<i64>,
    ) -> ServerCall {
        let id = server_id.unwrap_or_else(|| self.next_server_id.fetch_add(1, Ordering::SeqCst));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            id,
            PendingServerRequest {
                sender: tx,
                thread: thread.to_string(),
            },
        );
        self.broadcast(json!({
            "id": id,
            "method": "item/commandExecution/requestApproval",
            "params": {
                "itemId": item,
                "threadId": thread,
                "turnId": turn,
                "startedAtMs": now_millis(),
                "approvalId": null,
                "command": "rm -rf build",
                "reason": "needs to remove the build directory",
            },
        }))
        .await;
        ServerCall { id, receiver: rx }
    }

    pub async fn request_file_change(&self, thread: &str, turn: &str, item: &str) -> ServerCall {
        let id = self.next_server_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            id,
            PendingServerRequest {
                sender: tx,
                thread: thread.to_string(),
            },
        );
        self.broadcast(json!({
            "id": id,
            "method": "item/fileChange/requestApproval",
            "params": {
                "itemId": item,
                "threadId": thread,
                "turnId": turn,
                "startedAtMs": now_millis(),
                "grantRoot": "/tmp/project",
                "reason": "write outside the workspace",
            },
        }))
        .await;
        ServerCall { id, receiver: rx }
    }

    pub async fn request_user_input(
        &self,
        thread: &str,
        turn: &str,
        item: &str,
        question_id: &str,
        allow_free_text: bool,
    ) -> ServerCall {
        let id = self.next_server_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            id,
            PendingServerRequest {
                sender: tx,
                thread: thread.to_string(),
            },
        );
        self.broadcast(json!({
            "id": id,
            "method": "item/tool/requestUserInput",
            "params": {
                "itemId": item,
                "threadId": thread,
                "turnId": turn,
                "questions": [{
                    "id": question_id,
                    "header": "Confirm",
                    "question": "Proceed with the plan?",
                    "isOther": allow_free_text,
                    "isSecret": false,
                    "options": [
                        {"label": "Yes", "description": "continue"},
                        {"label": "No", "description": "stop"},
                    ],
                }],
            },
        }))
        .await;
        ServerCall { id, receiver: rx }
    }

    /// Simulate a turn started by another client (e.g. a terminal) and observe
    /// the committed output through the adapter's watch stream.
    pub async fn terminal_turn(&self, thread: &str, text: &str) -> String {
        let turn_id = format!(
            "turn-{}",
            self.store.next_turn.fetch_add(1, Ordering::SeqCst)
        );
        let user_item = self.store.new_item("userMessage", text);
        {
            let mut threads = self.store.threads.lock().await;
            if let Some(entry) = threads.iter_mut().find(|entry| entry.id == thread) {
                entry.materialized = true;
                entry.active_turn = Some(turn_id.clone());
                entry.status = "active".into();
                entry.updated_at = now_seconds();
                entry.preview = text.into();
                entry.turns.push(FakeTurn {
                    id: turn_id.clone(),
                    status: "inProgress".into(),
                    items: vec![user_item.clone()],
                    started_at: now_seconds(),
                    completed_at: None,
                });
            }
        }
        self.broadcast(json!({
            "method": "thread/status/changed",
            "params": {"threadId": thread, "status": {"type": "active", "activeFlags": []}},
        }))
        .await;
        self.broadcast(json!({
            "method": "turn/started",
            "params": {
                "threadId": thread,
                "turn": {"id": turn_id, "items": [], "itemsView": "notLoaded", "status": "inProgress", "startedAt": now_seconds()},
            },
        }))
        .await;
        self.broadcast(json!({
            "method": "item/completed",
            "params": {"threadId": thread, "turnId": turn_id, "item": user_item, "completedAtMs": now_millis()},
        }))
        .await;
        turn_id
    }

    /// Finish an in-progress turn with a committed assistant message.
    pub async fn complete_turn(&self, thread: &str, turn_id: &str, text: &str) {
        let sink = FrameSink::Clients(Arc::clone(&self.clients));
        complete_turn_inner(&self.store, &sink, thread, turn_id, text).await;
    }

    /// Resolve a pending native request without a client answer (for example a
    /// turn that ended and cancelled its question).
    pub async fn resolve_pending_request(&self, id: i64) {
        let pending = self.pending.lock().await.remove(&id);
        if let Some(pending) = pending {
            self.resolved.lock().await.insert(id);
            self.broadcast(json!({
                "method": "serverRequest/resolved",
                "params": {"requestId": id, "threadId": pending.thread},
            }))
            .await;
        }
    }

    pub async fn resolved_ids(&self) -> Vec<i64> {
        self.resolved.lock().await.iter().copied().collect()
    }
}

async fn spawn_client(
    stream: UnixStream,
    client_id: u64,
    store: Arc<FakeStore>,
    clients: Arc<Mutex<Vec<Client>>>,
    pending: Arc<Mutex<HashMap<i64, PendingServerRequest>>>,
    shutdown: Arc<Notify>,
) {
    let Ok(websocket) = accept_async(stream).await else {
        return;
    };
    let (mut sink, mut source) = websocket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    clients.lock().await.push(Client { id: client_id, tx });

    let writer_shutdown = Arc::clone(&shutdown);
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writer_shutdown.notified() => break,
                message = rx.recv() => {
                    let Some(value) = message else { break };
                    if value.get("__test").and_then(Value::as_str) == Some("close") {
                        break;
                    }
                    if sink
                        .send(Message::Text(value.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        let _ = sink.close().await;
    });

    let handler = FakeHandler {
        dispatcher: FakeDispatcher {
            store,
            sink: FrameSink::Clients(Arc::clone(&clients)),
            experimental: AtomicBool::new(false),
        },
        pending: Arc::clone(&pending),
    };
    while let Some(Ok(message)) = source.next().await {
        let text = match message {
            Message::Text(text) => text.to_string(),
            Message::Binary(bytes) => String::from_utf8_lossy(&bytes).to_string(),
            Message::Close(_) => break,
            _ => continue,
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if let Some(response) = handler.handle(value).await {
            if let Some(client) = clients
                .lock()
                .await
                .iter()
                .find(|client| client.id == client_id)
            {
                let _ = client.tx.send(response);
            }
        }
    }
    clients.lock().await.retain(|client| client.id != client_id);
    writer.abort();
}

/// Outbound frame sink shared by the in-process WebSocket fake and the
/// re-executed stdio fake. Both servers use one dispatcher; only the sink and
/// the server-initiated-request handling differ.
#[derive(Clone)]
pub(crate) enum FrameSink {
    /// Broadcast to every connected WebSocket client (the pinned server
    /// broadcasts notifications to all of its clients).
    Clients(Arc<Mutex<Vec<Client>>>),
    /// NDJSON frames drained by a blocking writer thread in the stdio entry
    /// test. `Sender` is not `Sync`, so the mutex makes the sink shareable
    /// across the auto-complete task.
    Stdout(Arc<std::sync::Mutex<std::sync::mpsc::Sender<Value>>>),
}

impl FrameSink {
    pub async fn send(&self, value: Value) {
        match self {
            Self::Clients(clients) => {
                let clients = clients.lock().await;
                for client in clients.iter() {
                    let _ = client.tx.send(value.clone());
                }
            }
            Self::Stdout(sender) => {
                let _ = sender
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .send(value);
            }
        }
    }
}

/// Transport-agnostic request dispatcher: the WebSocket fake and the stdio
/// fake share this exact request and notification behavior.
pub(crate) struct FakeDispatcher {
    store: Arc<FakeStore>,
    sink: FrameSink,
    experimental: AtomicBool,
}

impl FakeDispatcher {
    pub fn new(store: Arc<FakeStore>, sink: FrameSink) -> Self {
        Self {
            store,
            sink,
            experimental: AtomicBool::new(false),
        }
    }

    /// Send one frame to every connected client (one stdio stream).
    pub async fn send_frame(&self, value: Value) {
        self.sink.send(value).await;
    }

    async fn broadcast(&self, value: Value) {
        self.sink.send(value).await;
    }
}

/// Per-WebSocket-client wrapper that additionally routes responses to
/// server-initiated requests (approvals/questions), which only the external
/// harness exercises.
struct FakeHandler {
    dispatcher: FakeDispatcher,
    pending: Arc<Mutex<HashMap<i64, PendingServerRequest>>>,
}

impl FakeHandler {
    async fn handle(&self, value: Value) -> Option<Value> {
        let id = value.get("id").cloned();
        let method = value.get("method").and_then(Value::as_str);
        if method.is_none() {
            // Response to a server-initiated request. The first valid response
            // wins; every client is told that the request resolved.
            if let Some(id) = id.and_then(|id| id.as_i64()) {
                let pending = self.pending.lock().await.remove(&id);
                if let Some(pending) = pending {
                    let _ = pending.sender.send(
                        value
                            .get("result")
                            .cloned()
                            .or_else(|| {
                                value
                                    .get("error")
                                    .cloned()
                                    .map(|error| json!({ "error": error }))
                            })
                            .unwrap_or(Value::Null),
                    );
                    self.dispatcher
                        .broadcast(json!({
                            "method": "serverRequest/resolved",
                            "params": {"requestId": id, "threadId": pending.thread},
                        }))
                        .await;
                }
            }
            return None;
        }
        let method = method.unwrap().to_string();
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let result = self.dispatcher.call(&method, params).await?;
        let id = id?;
        Some(match result {
            Ok(result) => json!({"id": id, "result": result}),
            Err((code, message)) => json!({"id": id, "error": {"code": code, "message": message}}),
        })
    }
}

impl FakeDispatcher {
    async fn call(&self, method: &str, params: Value) -> Option<Result<Value, (i64, String)>> {
        self.store.log(method).await;
        if let Some(overridden) = self.store.next_override(method).await {
            return Some(match overridden {
                Override::Result(value) => Ok(value),
                Override::Error(code, message) => Err((code, message)),
                Override::Silence => return None,
                Override::Delay(delay) => {
                    tokio::time::sleep(delay).await;
                    self.dispatch(method, params).await
                }
            });
        }
        Some(self.dispatch(method, params).await)
    }

    async fn dispatch(&self, method: &str, params: Value) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => {
                if params
                    .get("capabilities")
                    .and_then(|capabilities| capabilities.get("experimentalApi"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.experimental.store(true, Ordering::SeqCst);
                }
                Ok(json!({
                    "userAgent": format!(
                        "whalerein-hub/{} (FakeOS; arm64) fake (whalerein-hub; test)",
                        self.store.server_version
                    ),
                    "codexHome": self.store.home.to_string_lossy(),
                    "platformFamily": "unix",
                    "platformOs": "macos",
                }))
            }
            "initialized" => Ok(Value::Null),
            "account/read" => Ok(json!({
                "account": self.store.account_email.as_ref().map(|email| json!({
                    "type": self.store.account_kind,
                    "email": email,
                    "planType": "plus",
                })),
                "requiresOpenaiAuth": true,
            })),
            "thread/list" => {
                let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                let cursor = params
                    .get("cursor")
                    .and_then(Value::as_str)
                    .and_then(|cursor| cursor.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut threads = self.store.threads.lock().await.clone();
                threads.sort_by_key(|thread| std::cmp::Reverse(thread.updated_at));
                let total = threads.len();
                let end = (cursor + limit).min(total);
                let data: Vec<Value> = threads
                    .get(cursor..end)
                    .unwrap_or_default()
                    .iter()
                    .map(|thread| thread.to_value(false))
                    .collect();
                let next = (end < total).then(|| end.to_string());
                Ok(json!({"data": data, "nextCursor": next, "backwardsCursor": null}))
            }
            "thread/loaded/list" => {
                let threads = self.store.threads.lock().await;
                let data: Vec<_> = threads.iter().map(|thread| thread.id.as_str()).collect();
                Ok(json!({"data": data, "nextCursor": null}))
            }
            "thread/start" => {
                let cwd = params
                    .get("cwd")
                    .and_then(Value::as_str)
                    .unwrap_or("/tmp")
                    .to_string();
                let number = self.store.next_thread.fetch_add(1, Ordering::SeqCst);
                let id = format!("thr-{number:04}");
                let thread = FakeThread {
                    id: id.clone(),
                    session_id: id.clone(),
                    cwd,
                    path: self.store.rollout_path(&id),
                    preview: String::new(),
                    name: None,
                    updated_at: now_seconds(),
                    status: "idle".into(),
                    forked_from: None,
                    turns: Vec::new(),
                    model: "model-a".into(),
                    effort: Some("medium".into()),
                    materialized: false,
                    active_turn: None,
                    source: "vscode".into(),
                };
                self.store.threads.lock().await.push(thread.clone());
                self.broadcast(json!({
                    "method": "thread/started",
                    "params": {"thread": thread.to_value(false)},
                }))
                .await;
                Ok(json!({
                    "thread": thread.to_value(false),
                    "model": thread.model,
                    "reasoningEffort": thread.effort,
                    "modelProvider": "openai",
                    "cwd": thread.cwd,
                    "approvalPolicy": "on-request",
                    "approvalsReviewer": "user",
                    "sandbox": {"type": "readOnly", "networkAccess": false},
                }))
            }
            "thread/read" => {
                let thread_id = required_str(&params, "threadId")?;
                let include_turns = params
                    .get("includeTurns")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let threads = self.store.threads.lock().await;
                let Some(thread) = threads.iter().find(|thread| thread.id == thread_id) else {
                    return Err((-32600, format!("invalid thread id: {thread_id}")));
                };
                if include_turns && !thread.materialized {
                    return Err((
                        -32600,
                        format!("thread {thread_id} is not materialized yet; includeTurns is unavailable before first user message"),
                    ));
                }
                Ok(json!({"thread": thread.to_value(include_turns)}))
            }
            "thread/turns/list" => {
                if !self.experimental.load(Ordering::SeqCst) {
                    return Err((
                        -32600,
                        "thread/turns/list requires experimentalApi capability".into(),
                    ));
                }
                let thread_id = required_str(&params, "threadId")?;
                let threads = self.store.threads.lock().await;
                let Some(thread) = threads.iter().find(|thread| thread.id == thread_id) else {
                    return Err((-32600, format!("invalid thread id: {thread_id}")));
                };
                if !thread.materialized {
                    return Err((
                        -32600,
                        format!("thread {thread_id} is not materialized yet; thread/turns/list is unavailable before first user message"),
                    ));
                }
                let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
                let cursor = params
                    .get("cursor")
                    .and_then(Value::as_str)
                    .and_then(|cursor| cursor.parse::<usize>().ok())
                    .unwrap_or(0);
                let desc = params
                    .get("sortDirection")
                    .and_then(Value::as_str)
                    .is_some_and(|dir| dir == "desc");
                let ordered: Vec<&FakeTurn> = if desc {
                    thread.turns.iter().rev().collect()
                } else {
                    thread.turns.iter().collect()
                };
                let total = ordered.len();
                let end = (cursor + limit).min(total);
                let items_view = params
                    .get("itemsView")
                    .and_then(Value::as_str)
                    .unwrap_or("summary");
                let data: Vec<Value> = ordered
                    .get(cursor..end)
                    .unwrap_or_default()
                    .iter()
                    .map(|turn| turn.to_view(items_view))
                    .collect();
                let next = (end < total).then(|| end.to_string());
                Ok(json!({"data": data, "nextCursor": next, "backwardsCursor": null}))
            }
            "thread/resume" => {
                let thread_id = required_str(&params, "threadId")?;
                let model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let effort = params
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let mut threads = self.store.threads.lock().await;
                let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id) else {
                    return Err((-32600, format!("invalid thread id: {thread_id}")));
                };
                if !thread.materialized {
                    return Err((
                        -32600,
                        format!("no rollout found for thread id {thread_id}"),
                    ));
                }
                if let Some(model) = model {
                    thread.model = model;
                }
                if let Some(effort) = effort {
                    thread.effort = Some(effort);
                }
                Ok(json!({
                    "thread": thread.to_value(false),
                    "model": thread.model,
                    "reasoningEffort": thread.effort,
                    "modelProvider": "openai",
                    "cwd": thread.cwd,
                    "approvalPolicy": "on-request",
                    "approvalsReviewer": "user",
                    "sandbox": {"type": "readOnly", "networkAccess": false},
                }))
            }
            "thread/fork" => {
                let thread_id = required_str(&params, "threadId")?;
                let mut threads = self.store.threads.lock().await;
                let Some(parent) = threads
                    .iter()
                    .find(|thread| thread.id == thread_id)
                    .cloned()
                else {
                    return Err((-32600, format!("invalid thread id: {thread_id}")));
                };
                if !parent.materialized {
                    return Err((
                        -32600,
                        format!("no rollout found for thread id {thread_id}"),
                    ));
                }
                let number = self.store.next_thread.fetch_add(1, Ordering::SeqCst);
                let child_id = format!("thr-{number:04}");
                let child = FakeThread {
                    id: child_id.clone(),
                    session_id: child_id.clone(),
                    cwd: parent.cwd.clone(),
                    path: self.store.rollout_path(&child_id),
                    preview: parent.preview.clone(),
                    name: None,
                    updated_at: now_seconds(),
                    status: "idle".into(),
                    forked_from: Some(parent.id.clone()),
                    turns: parent.turns.clone(),
                    model: parent.model.clone(),
                    effort: parent.effort.clone(),
                    materialized: true,
                    active_turn: None,
                    source: "vscode".into(),
                };
                threads.push(child.clone());
                Ok(json!({
                    "thread": child.to_value(true),
                    "model": child.model,
                    "reasoningEffort": child.effort,
                    "modelProvider": "openai",
                    "cwd": child.cwd,
                    "approvalPolicy": "on-request",
                    "approvalsReviewer": "user",
                    "sandbox": {"type": "readOnly", "networkAccess": false},
                }))
            }
            "model/list" => {
                let models = self.store.models.lock().await;
                let data: Vec<Value> = models
                    .iter()
                    .map(|model| {
                        json!({
                            "id": model.id,
                            "model": model.id,
                            "displayName": model.display_name,
                            "description": model.display_name,
                            "hidden": false,
                            "isDefault": model.id == "model-a",
                            "defaultReasoningEffort": model.default_effort,
                            "supportedReasoningEfforts": model.efforts.iter().map(|effort| {
                                json!({"reasoningEffort": effort, "description": effort})
                            }).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                Ok(json!({"data": data, "nextCursor": null}))
            }
            "turn/start" => {
                let thread_id = required_str(&params, "threadId")?;
                let text = user_text(&params)?;
                let model = params
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let effort = params
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let user_item = self.store.new_item("userMessage", &text);
                let turn_id = format!(
                    "turn-{}",
                    self.store.next_turn.fetch_add(1, Ordering::SeqCst)
                );
                {
                    let mut threads = self.store.threads.lock().await;
                    let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id)
                    else {
                        return Err((-32600, format!("invalid thread id: {thread_id}")));
                    };
                    if thread.active_turn.is_some()
                        && self.store.reject_second_turn.load(Ordering::SeqCst)
                    {
                        return Err((-32600, "turn already active".into()));
                    }
                    if let Some(model) = model {
                        thread.model = model;
                    }
                    if let Some(effort) = effort {
                        thread.effort = Some(effort);
                    }
                    thread.materialized = true;
                    thread.active_turn = Some(turn_id.clone());
                    thread.status = "active".into();
                    thread.preview = text.clone();
                    thread.updated_at = now_seconds();
                    thread.turns.push(FakeTurn {
                        id: turn_id.clone(),
                        status: "inProgress".into(),
                        items: vec![user_item.clone()],
                        started_at: now_seconds(),
                        completed_at: None,
                    });
                }
                self.broadcast(json!({
                    "method": "thread/status/changed",
                    "params": {"threadId": thread_id, "status": {"type": "active", "activeFlags": []}},
                }))
                .await;
                self.broadcast(json!({
                    "method": "turn/started",
                    "params": {
                        "threadId": thread_id,
                        "turn": {"id": turn_id, "items": [], "itemsView": "notLoaded", "status": "inProgress", "startedAt": now_seconds()},
                    },
                }))
                .await;
                self.broadcast(json!({
                    "method": "item/started",
                    "params": {"threadId": thread_id, "turnId": turn_id, "item": user_item, "startedAtMs": now_millis()},
                }))
                .await;
                self.broadcast(json!({
                    "method": "item/completed",
                    "params": {"threadId": thread_id, "turnId": turn_id, "item": user_item, "completedAtMs": now_millis()},
                }))
                .await;
                if self.store.auto_complete.load(Ordering::SeqCst) {
                    let store = Arc::clone(&self.store);
                    let sink = self.sink.clone();
                    let thread = thread_id.to_string();
                    let turn = turn_id.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        complete_turn_inner(
                            &store,
                            &sink,
                            &thread,
                            &turn,
                            &format!("reply {turn}"),
                        )
                        .await;
                    });
                }
                Ok(json!({
                    "turn": {"id": turn_id, "items": [], "itemsView": "notLoaded", "status": "inProgress", "startedAt": now_seconds()},
                }))
            }
            "turn/steer" => {
                let thread_id = required_str(&params, "threadId")?;
                let expected = required_str(&params, "expectedTurnId")?;
                let text = user_text(&params)?;
                let thread = {
                    let threads = self.store.threads.lock().await;
                    threads
                        .iter()
                        .find(|thread| thread.id == thread_id)
                        .cloned()
                };
                let Some(thread) = thread else {
                    return Err((-32600, format!("invalid thread id: {thread_id}")));
                };
                if thread.active_turn.as_deref() != Some(expected.as_str()) {
                    return Err((-32600, "no active turn to steer".into()));
                }
                let item = self.store.new_item("userMessage", &text);
                {
                    let mut threads = self.store.threads.lock().await;
                    if let Some(entry) = threads.iter_mut().find(|entry| entry.id == thread_id) {
                        if let Some(turn) = entry.turns.iter_mut().find(|turn| turn.id == expected)
                        {
                            turn.items.push(item.clone());
                        }
                        entry.updated_at = now_seconds();
                    }
                }
                self.broadcast(json!({
                    "method": "item/completed",
                    "params": {"threadId": thread_id, "turnId": expected, "item": item, "completedAtMs": now_millis()},
                }))
                .await;
                Ok(json!({"turnId": expected}))
            }
            "turn/interrupt" => {
                let thread_id = required_str(&params, "threadId")?;
                let turn_id = required_str(&params, "turnId")?;
                let completed = {
                    let mut threads = self.store.threads.lock().await;
                    let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id)
                    else {
                        return Err((-32600, format!("invalid thread id: {thread_id}")));
                    };
                    if thread.active_turn.as_deref() != Some(turn_id.as_str()) {
                        return Err((-32600, "no active turn to interrupt".into()));
                    }
                    let Some(turn) = thread.turns.iter_mut().find(|turn| turn.id == turn_id) else {
                        return Err((-32600, "no active turn to interrupt".into()));
                    };
                    turn.status = "interrupted".into();
                    turn.completed_at = Some(now_seconds());
                    thread.active_turn = None;
                    thread.status = "idle".into();
                    thread.updated_at = now_seconds();
                    turn.clone()
                };
                self.broadcast(json!({
                    "method": "turn/completed",
                    "params": {"threadId": thread_id, "turn": completed.to_value(true)},
                }))
                .await;
                self.broadcast(json!({
                    "method": "thread/status/changed",
                    "params": {"threadId": thread_id, "status": {"type": "idle"}},
                }))
                .await;
                Ok(json!({}))
            }
            other => Err((-32601, format!("unsupported method {other}"))),
        }
    }
}

async fn complete_turn_inner(
    store: &Arc<FakeStore>,
    sink: &FrameSink,
    thread: &str,
    turn_id: &str,
    text: &str,
) {
    let agent_item = store.new_item("agentMessage", text);
    let completed_turn = {
        let mut threads = store.threads.lock().await;
        let Some(entry) = threads.iter_mut().find(|entry| entry.id == thread) else {
            return;
        };
        let Some(turn) = entry.turns.iter_mut().find(|turn| turn.id == turn_id) else {
            return;
        };
        turn.items.push(agent_item.clone());
        turn.status = "completed".into();
        turn.completed_at = Some(now_seconds());
        entry.active_turn = None;
        entry.status = "idle".into();
        entry.updated_at = now_seconds();
        turn.clone()
    };
    sink.send(json!({
        "method": "item/agentMessage/delta",
        "params": {"threadId": thread, "turnId": turn_id, "itemId": agent_item["id"], "delta": "streaming "},
    }))
    .await;
    sink.send(json!({
        "method": "item/completed",
        "params": {"threadId": thread, "turnId": turn_id, "item": agent_item, "completedAtMs": now_millis()},
    }))
    .await;
    sink.send(json!({
        "method": "turn/completed",
        "params": {"threadId": thread, "turn": completed_turn.to_value(true)},
    }))
    .await;
    sink.send(json!({
        "method": "thread/status/changed",
        "params": {"threadId": thread, "status": {"type": "idle"}},
    }))
    .await;
}

fn required_str(params: &Value, field: &str) -> Result<String, (i64, String)> {
    params
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| (-32602, format!("missing {field}")))
}

fn user_text(params: &Value) -> Result<String, (i64, String)> {
    params
        .get("input")
        .and_then(Value::as_array)
        .and_then(|inputs| inputs.first())
        .and_then(|input| input.get("text"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| (-32602, "missing text input".into()))
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Broadcast notifications to every client, not just the requesting one. This
/// mirrors the pinned server's cross-client conversation stream.
pub fn spawn_broadcast(server: &FakeServer, value: Value) {
    let clients = server.clients.clone();
    tokio::spawn(async move {
        let clients = clients.lock().await;
        for client in clients.iter() {
            let _ = client.tx.send(value.clone());
        }
    });
}

pub async fn wait_for<F>(mut predicate: F)
where
    F: FnMut() -> bool,
{
    for _ in 0..100 {
        if predicate() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("condition not met");
}

pub async fn wait_until_clients(server: &FakeServer, count: usize) {
    for _ in 0..200 {
        if server.client_count().await >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("clients did not attach");
}

/// Wait until the fake server's method log contains `method`.
pub async fn wait_for_log(store: &FakeStore, method: &str) {
    for _ in 0..400 {
        if store.log.lock().await.iter().any(|entry| entry == method) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("{method} was not requested");
}

/// Wait until the adapter observes the closed transport. A mutation dispatched
/// afterwards provably never enters the writer queue, so its outcome must be a
/// definite not-sent failure rather than a race against the reader task.
pub async fn wait_for_dead_transport(connection: &Arc<dyn AgentConnection>) {
    for _ in 0..200 {
        if let Err(whalerein_hub_codex::AdapterError::Transport(detail)) =
            connection.list_sessions(None).await
        {
            if detail.contains("connection is not alive") {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("adapter did not observe the closed transport");
}
// ---------------------------------------------------------------------------
// Adapter helpers.
// ---------------------------------------------------------------------------

use std::time::Duration;
use whalerein_hub_codex::{
    AgentAdapter, AgentConnection, AttachedInstance, CodexAdapter, CodexAdapterConfig,
    ExternalEndpoint,
};

/// Adapter configured against exactly one external Unix socket. The managed
/// data root is pointed at a fresh temporary directory so a real `codex` on
/// `PATH` is never launched by these tests.
pub fn external_adapter(store: &FakeStore, socket: &Path, binary: &Path) -> CodexAdapter {
    external_adapter_with_home(store, socket, binary, store.home.clone())
}

pub fn external_adapter_with_home(
    store: &FakeStore,
    socket: &Path,
    binary: &Path,
    home: PathBuf,
) -> CodexAdapter {
    external_adapter_with_timeout(store, socket, binary, home, Duration::from_secs(3))
}

pub fn external_adapter_with_timeout(
    _store: &FakeStore,
    socket: &Path,
    binary: &Path,
    home: PathBuf,
    request_timeout: Duration,
) -> CodexAdapter {
    // The local profile stays inert: discovery is pointed at a binary that
    // never reports a supported release, and at a throwaway home so a real
    // `codex` on PATH is never launched by these tests.
    let local_home = tempfile::tempdir().unwrap().keep();
    CodexAdapter::new(CodexAdapterConfig {
        binary: Some(binary.to_path_buf()),
        codex_home: Some(local_home),
        label: "Fake Codex".into(),
        externals: vec![ExternalEndpoint {
            label: "Fake Codex".into(),
            descriptor: format!("unix:{}", socket.display()),
            data_root: home,
            store_id: None,
            opt_in: false,
            expected_account: None,
        }],
        allow_unverified_version: false,
        request_timeout,
        approval_ttl: Duration::from_secs(300),
        launch_timeout: Duration::from_secs(3),
    })
}

pub async fn attach_external(adapter: &CodexAdapter, socket: &Path) -> AttachedInstance {
    let descriptor = format!("unix:{}", socket.display());
    let candidate = adapter
        .discover()
        .await
        .expect("discovery")
        .into_iter()
        .find(|candidate| candidate.endpoint.descriptor == descriptor)
        .expect("configured external candidate");
    adapter.attach(&candidate).await.expect("attach external")
}

pub async fn attach_connection(
    adapter: &CodexAdapter,
    socket: &Path,
) -> std::sync::Arc<dyn AgentConnection> {
    attach_external(adapter, socket).await.connection
}

/// A binary path that exists but is not Codex, used to force discovery into a
/// deterministic install state without searching the host.
pub fn fake_binary(directory: &Path) -> PathBuf {
    let path = directory.join("codex-fake");
    std::fs::write(&path, b"#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

pub async fn wait_for_approvals(
    connection: &Arc<dyn AgentConnection>,
    session: Option<&whalerein_hub::types::NativeSessionId>,
    count: usize,
) -> Vec<whalerein_hub::types::ApprovalRequest> {
    for _ in 0..300 {
        let approvals = connection.approvals(session).await.unwrap();
        if approvals.len() >= count {
            return approvals;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("approvals did not arrive");
}

pub async fn wait_for_questions(
    connection: &Arc<dyn AgentConnection>,
    session: Option<&whalerein_hub::types::NativeSessionId>,
    count: usize,
) -> Vec<whalerein_hub::types::QuestionRequest> {
    for _ in 0..300 {
        let questions = connection.questions(session).await.unwrap();
        if questions.len() >= count {
            return questions;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("questions did not arrive");
}

pub async fn next_event(
    watch: &mut whalerein_hub::WatchStream,
) -> whalerein_hub::types::SourceEvent {
    tokio::time::timeout(Duration::from_secs(3), watch.events.recv())
        .await
        .expect("timed out waiting for an event")
        .expect("watch stream closed")
}

/// Collect history text seen by a watch until the predicate matches.
pub async fn collect_until<F>(
    watch: &mut whalerein_hub::WatchStream,
    mut predicate: F,
) -> Vec<String>
where
    F: FnMut(&[String]) -> bool,
{
    let mut texts = Vec::new();
    for _ in 0..100 {
        let event = next_event(watch).await;
        if let whalerein_hub::types::SourceEvent::HistoryBatch { messages, .. } = event {
            for message in messages {
                texts.push(message.text);
            }
        }
        if predicate(&texts) {
            return texts;
        }
    }
    panic!("expected history did not arrive: {texts:?}");
}

// ---------------------------------------------------------------------------
// Local stdio and external stdio fixture binaries.
// ---------------------------------------------------------------------------

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// A script that only answers `codex --version`. Enough for discovery tests
/// that need deterministic Installed/Unsupported/NotInstalled states without
/// launching an App Server.
#[cfg(unix)]
pub fn fake_version_binary(directory: &Path, release: &str) -> PathBuf {
    let path = directory.join("fake-codex-version");
    let body = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  printf '%s\\n' {}\n  exit 0\nfi\nexit 1\n",
        shell_quote(&format!("codex-cli {release}"))
    );
    write_executable(&path, &body);
    path
}

/// Knobs baked into the fake local `codex` wrapper script.
#[cfg(unix)]
#[derive(Clone)]
pub struct FakeLocalOptions {
    /// Release printed for `codex --version` (drives the install probe).
    pub probe_version: String,
    /// Release embedded in the `initialize` user agent.
    pub server_version: String,
    /// Home reported at `initialize`; defaults to the inherited `CODEX_HOME`.
    pub reported_home: Option<PathBuf>,
    /// Account email reported by `account/read`; `None` reports no account and
    /// therefore an unauthenticated profile.
    pub account_email: Option<String>,
    /// Account kind reported by `account/read`.
    pub account_kind: String,
}

#[cfg(unix)]
impl Default for FakeLocalOptions {
    fn default() -> Self {
        Self {
            probe_version: "0.130.0".into(),
            server_version: "0.130.0".into(),
            reported_home: None,
            account_email: Some("fixture@example.com".into()),
            account_kind: "chatgpt".into(),
        }
    }
}

/// Paths owned by a re-executed local stdio fake.
#[cfg(unix)]
pub struct FakeLocal {
    pub binary: PathBuf,
    /// Written by the wrapper script with the App Server child's PID before it
    /// `exec`s the entry test, so a test can prove the process was reaped.
    pub pid_file: PathBuf,
}

/// A fake `codex` binary for the default lazy local profile.
///
/// - `--version` prints the optioned probe release.
/// - `app-server --listen stdio://` records its PID and re-executes this test
///   binary's ignored `fake_local_server_entry` test, which speaks
///   newline-delimited JSON on the App Server pipe. Knobs travel through the
///   `WHALEREIN_FAKE_*` environment variables.
pub fn fake_local_binary(directory: &Path, options: &FakeLocalOptions) -> FakeLocal {
    let binary = directory.join("fake-codex-local");
    let pid_file = directory.join("fake-local.pid");
    let log_file = directory.join("fake-local.log");
    let test_binary = std::env::current_exe().unwrap();
    let mut body = String::from("#!/bin/sh\n");
    body.push_str("if [ \"$1\" = \"--version\" ]; then\n");
    body.push_str(&format!(
        "  printf '%s\\n' {}\n  exit 0\nfi\n",
        shell_quote(&format!("codex-cli {}", options.probe_version))
    ));
    body.push_str("if [ \"$1\" = \"app-server\" ]; then\n");
    body.push_str(&format!(
        "  echo $$ > {}\n",
        shell_quote(&pid_file.to_string_lossy())
    ));
    body.push_str(&format!(
        "  export WHALEREIN_FAKE_VERSION={}\n",
        shell_quote(&options.server_version)
    ));
    body.push_str(&format!(
        "  export WHALEREIN_FAKE_ACCOUNT_KIND={}\n",
        shell_quote(&options.account_kind)
    ));
    match &options.account_email {
        Some(email) => body.push_str(&format!(
            "  export WHALEREIN_FAKE_ACCOUNT_EMAIL={}\n",
            shell_quote(email)
        )),
        None => body.push_str("  export WHALEREIN_FAKE_ACCOUNT_EMAIL=\n"),
    }
    if let Some(home) = &options.reported_home {
        body.push_str(&format!(
            "  export WHALEREIN_FAKE_HOME={}\n",
            shell_quote(&home.to_string_lossy())
        ));
    } else {
        // Default: report the `CODEX_HOME` the adapter launched the child with,
        // which is the configured home it verifies against.
        body.push_str("  export WHALEREIN_FAKE_HOME=\"$CODEX_HOME\"\n");
    }
    body.push_str(&format!(
        "  export WHALEREIN_FAKE_PID_FILE={}\n",
        shell_quote(&pid_file.to_string_lossy())
    ));
    // libtest prints its own progress on stdout. Duplicate the App Server pipe
    // onto fd 3 and send the harness output to a log file so the NDJSON stream
    // the adapter reads on stdout stays clean.
    body.push_str("  exec 3>&1\n");
    body.push_str(&format!(
        "  exec {} --ignored --exact support::fake_local_server_entry >/dev/null 2>>{}\n",
        shell_quote(&test_binary.to_string_lossy()),
        shell_quote(&log_file.to_string_lossy())
    ));
    body.push_str("fi\nexit 1\n");
    write_executable(&binary, &body);
    FakeLocal { binary, pid_file }
}

/// Re-executed by [`fake_local_binary`] as the lazily started App Server.
///
/// It shares [`FakeDispatcher`] with the in-process WebSocket fake, so the
/// request behavior is identical. What it does not implement is the
/// server-initiated approval/question request stream: local-profile tests use
/// only the local lifecycle (attach, list, session creation), and the external
/// harness covers approvals and questions.
#[cfg(unix)]
#[tokio::test]
#[ignore = "re-executed by fake_local_binary; not a standalone test"]
async fn fake_local_server_entry() {
    use std::io::{BufRead, Write};
    use std::os::fd::FromRawFd;

    // The wrapper script exports this; a plain `--ignored` run must not touch
    // the inherited file descriptors.
    let Some(_pid_file) = std::env::var_os("WHALEREIN_FAKE_PID_FILE") else {
        return;
    };
    let home = std::env::var_os("WHALEREIN_FAKE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
        .expect("the fake local server needs a Codex home");
    let mut store = FakeStore::new(home);
    {
        let store = Arc::get_mut(&mut store).expect("sole owner");
        if let Ok(version) = std::env::var("WHALEREIN_FAKE_VERSION") {
            if !version.is_empty() {
                store.server_version = version;
            }
        }
        if let Ok(kind) = std::env::var("WHALEREIN_FAKE_ACCOUNT_KIND") {
            if !kind.is_empty() {
                store.account_kind = kind;
            }
        }
        store.account_email = std::env::var("WHALEREIN_FAKE_ACCOUNT_EMAIL")
            .ok()
            .filter(|email| !email.is_empty());
    }

    // fd 3 is a duplicate of the App Server pipe (see `fake_local_binary`).
    let output = unsafe { std::fs::File::from_raw_fd(3) };
    let (out_tx, out_rx) = std::sync::mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let mut out = std::io::BufWriter::new(output);
        for value in out_rx {
            if writeln!(out, "{value}").is_err() || out.flush().is_err() {
                break;
            }
        }
    });
    let dispatcher = FakeDispatcher::new(
        store,
        FrameSink::Stdout(Arc::new(std::sync::Mutex::new(out_tx))),
    );

    // stdin is a blocking pipe; read it on a dedicated thread and feed the
    // async dispatcher.
    let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if in_tx.send(value).is_err() {
                break;
            }
        }
    });

    while let Some(value) = in_rx.recv().await {
        let id = value.get("id").cloned();
        let Some(method) = value
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            // Response to a server-initiated request; the local profile never
            // sends those, so there is nothing to route.
            continue;
        };
        if id.is_none() {
            // Client notification (`initialized`): no reply is expected, but it
            // still has to reach the dispatcher for `initialized` handling.
            let _ = dispatcher.call(&method, Value::Null).await;
            continue;
        }
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        let Some(result) = dispatcher.call(&method, params).await else {
            continue;
        };
        let id = id.expect("checked above");
        let response = match result {
            Ok(result) => json!({"id": id, "result": result}),
            Err((code, message)) => json!({"id": id, "error": {"code": code, "message": message}}),
        };
        dispatcher.send_frame(response).await;
    }
}

/// A fake stdio App Server that answers initialize and account/read. Request
/// ids are fixed because attach issues exactly those two requests.
pub fn fake_stdio_binary(
    directory: &Path,
    server_version: &str,
    account: Option<(&str, &str)>,
) -> PathBuf {
    let path = directory.join("fake-codex-stdio");
    let account_body = match account {
        Some((kind, email)) => format!(
            "\"account\":{{\"type\":\"{kind}\",\"email\":\"{email}\",\"planType\":\"plus\"}},\"requiresOpenaiAuth\":true"
        ),
        None => "\"account\":null,\"requiresOpenaiAuth\":false".into(),
    };
    let body = format!(
        "#!/bin/sh\n\
         while IFS= read -r line; do\n\
         case \"$line\" in\n\
         *'\"method\":\"initialize\"'*)\n\
         printf '{{\"id\":1,\"result\":{{\"codexHome\":\"%s\",\"userAgent\":\"whalerein-hub/{version} (FakeOS; arm64) fake\",\"platformFamily\":\"unix\",\"platformOs\":\"macos\"}}}}\\n' \"$CODEX_HOME\"\n\
         ;;\n\
         *'\"method\":\"account/read\"'*)\n\
         printf '{{\"id\":2,\"result\":{{{account}}}}}\n'\n\
         exit 0\n\
         ;;\n\
         esac\n\
         done\n",
        version = server_version,
        account = account_body
    );
    write_executable(&path, &body);
    path
}
