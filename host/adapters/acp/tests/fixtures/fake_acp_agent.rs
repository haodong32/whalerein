//! A real, minimal ACP v1 agent used by the cross-process contract tests.
//!
//! This is a test fixture, not a product. It speaks the same wire protocol as a
//! real agent — newline-delimited JSON-RPC 2.0 over stdio — so the contract
//! tests exercise the real adapter against a real child process instead of
//! mocking adapter internals.
//!
//! Scenario selection is driven by keywords in the prompt text, and every
//! observable decision is logged to `FAKE_ACP_LOG` (method names and
//! non-content parameters only; prompt text is never logged).

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

type Out = Arc<Mutex<std::io::Stdout>>;

struct SessionInfo {
    id: String,
    cwd: String,
    title: String,
    updated_at: i64,
}

struct Shared {
    out: Out,
    log: Option<Arc<Mutex<std::fs::File>>>,
    sessions: Mutex<Vec<SessionInfo>>,
    cancels: Mutex<HashMap<String, bool>>,
    permissions: Mutex<HashMap<u64, mpsc::Sender<String>>>,
    permission_seq: AtomicU64,
    session_seq: AtomicU64,
    load_capable: bool,
    list_capable: bool,
    unauthenticated: bool,
    /// When set the agent exposes no `model` session configuration option and
    /// only the legacy `session/set_model` verb, like the early agents that
    /// predate the canonical selector.
    legacy_set_model: bool,
}

impl Shared {
    fn send(&self, frame: Value) {
        let mut out = self.out.lock().unwrap();
        let line = serde_json::to_string(&frame).unwrap();
        let _ = out.write_all(line.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }

    fn respond(&self, id: &Value, result: Value) {
        self.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn respond_error(&self, id: &Value, code: i64, message: &str) {
        self.send(
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
        );
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn log_entry(&self, entry: Value) {
        if let Some(log) = &self.log {
            let mut log = log.lock().unwrap();
            let _ = writeln!(log, "{entry}");
            let _ = log.flush();
        }
    }

    fn update(&self, session_id: &str, update: Value) {
        self.notify(
            "session/update",
            json!({ "sessionId": session_id, "update": update }),
        );
    }

    fn cancelled(&self, session_id: &str) -> bool {
        self.cancels
            .lock()
            .unwrap()
            .get(session_id)
            .copied()
            .unwrap_or(false)
    }
}

fn main() {
    if let Ok(path) = std::env::var("FAKE_ACP_PID") {
        if !path.is_empty() {
            let _ = std::fs::write(path, std::process::id().to_string());
        }
    }
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let log = std::env::var("FAKE_ACP_LOG")
        .ok()
        .filter(|path| !path.is_empty())
        .and_then(|path| {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok()
        })
        .map(|file| Arc::new(Mutex::new(file)));
    let seed_old = std::env::var("FAKE_ACP_SEED_OLD")
        .map(|value| value != "0")
        .unwrap_or(true);
    let mut sessions = Vec::new();
    if seed_old {
        sessions.push(SessionInfo {
            id: "sess-old".into(),
            cwd: "/tmp/fake-acp-old".into(),
            title: "Old session".into(),
            updated_at: 1_700_000_000_000,
        });
    }
    let shared = Arc::new(Shared {
        out,
        log,
        sessions: Mutex::new(sessions),
        cancels: Mutex::new(HashMap::new()),
        permissions: Mutex::new(HashMap::new()),
        permission_seq: AtomicU64::new(900),
        session_seq: AtomicU64::new(1),
        load_capable: std::env::var("FAKE_ACP_LOAD_CAPABLE")
            .map(|value| value != "0")
            .unwrap_or(true),
        list_capable: std::env::var("FAKE_ACP_LIST_CAPABLE")
            .map(|value| value != "0")
            .unwrap_or(true),
        unauthenticated: std::env::var("FAKE_ACP_UNAUTHENTICATED")
            .map(|value| value == "1")
            .unwrap_or(false),
        legacy_set_model: std::env::var("FAKE_ACP_LEGACY_SET_MODEL")
            .map(|value| value == "1")
            .unwrap_or(false),
    });

    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        line.clear();
        let read = stdin.lock().read_line(&mut line);
        match read {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = frame.get("method").and_then(Value::as_str);
        let id = frame.get("id").cloned();
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        match (method, id) {
            (Some(method), Some(id)) => handle_request(&shared, method, id, params),
            (Some(method), None) => handle_notification(&shared, method, params),
            (None, Some(id)) => handle_response(&shared, id, &frame),
            (None, None) => {}
        }
    }
}

fn handle_request(shared: &Arc<Shared>, method: &str, id: Value, params: Value) {
    match method {
        "initialize" => {
            if shared.unauthenticated {
                shared.respond_error(&id, -32000, "authentication required: run `agy auth login`");
                shared.log_entry(json!({ "method": "initialize", "unauthenticated": true }));
                return;
            }
            shared.log_entry(json!({ "method": "initialize" }));
            let capabilities = json!({
                "loadSession": shared.load_capable,
                "promptCapabilities": { "image": false, "audio": false, "embeddedContext": false },
                "sessionCapabilities": { "list": shared.list_capable },
            });
            shared.respond(
                &id,
                json!({
                    "protocolVersion": 1,
                    "agentInfo": { "name": "Fake ACP Agent", "version": "1.0.0" },
                    "agentCapabilities": capabilities,
                    "authMethods": [],
                }),
            );
        }
        "session/new" => {
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let sequence = shared.session_seq.fetch_add(1, Ordering::Relaxed);
            let session_id = format!("sess-{sequence}");
            shared.log_entry(json!({ "method": "session/new", "cwd": cwd }));
            shared.sessions.lock().unwrap().push(SessionInfo {
                id: session_id.clone(),
                cwd,
                title: String::new(),
                updated_at: 1_700_000_100_000,
            });
            // ACP v1 selects the model with a session configuration option; the
            // `models` array and `session/set_model` only exist in the legacy
            // variant this fixture can also emulate.
            let mut config_options = vec![json!({
                "id": "thought_level",
                "name": "Thought level",
                "category": "thought_level",
                "type": "select",
                "currentValue": "Low",
                "options": [
                    { "value": "Low", "name": "Low" },
                    { "value": "Medium", "name": "Medium" },
                    { "value": "High", "name": "High" }
                ]
            })];
            let mut response = json!({
                "sessionId": session_id,
                "modes": {
                    "currentModeId": "default",
                    "availableModes": [{ "id": "default", "name": "Default" }]
                },
            });
            if shared.legacy_set_model {
                response["models"] = json!([
                    { "modelId": "fake-default", "name": "Fake Default" },
                    { "modelId": "fake-pro", "name": "Fake Pro" }
                ]);
            } else {
                config_options.insert(
                    0,
                    json!({
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "fake-default",
                        "options": [
                            { "value": "fake-default", "name": "Fake Default" },
                            { "value": "fake-pro", "name": "Fake Pro" }
                        ]
                    }),
                );
            }
            response["configOptions"] = json!(config_options);
            shared.respond(&id, response);
        }
        "session/load" => {
            let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
                shared.respond_error(&id, -32602, "sessionId is required");
                return;
            };
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let session_id = session_id.to_string();
            shared.log_entry(
                json!({ "method": "session/load", "sessionId": session_id, "cwd": cwd }),
            );
            if !shared.load_capable {
                shared.respond_error(&id, -32601, "session/load is not supported");
                return;
            }
            // Replay is synchronous and ordered: exactly what a real agent does
            // before it answers the load request.
            shared.update(
                &session_id,
                json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "Replayed question" } }),
            );
            shared.update(
                &session_id,
                json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "Replayed reasoning" } }),
            );
            shared.update(
                &session_id,
                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Replayed answer" } }),
            );
            shared.update(
                &session_id,
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "replayed-call",
                    "title": "Replayed tool",
                    "kind": "read",
                    "status": "completed",
                    "content": [{ "type": "content", "content": { "type": "text", "text": "replayed output" } }]
                }),
            );
            let config_options = if shared.legacy_set_model {
                json!([{
                    "id": "thought_level",
                    "name": "Thought level",
                    "category": "thought_level",
                    "type": "select",
                    "currentValue": "High",
                    "options": [
                        { "value": "Low", "name": "Low" },
                        { "value": "High", "name": "High" }
                    ]
                }])
            } else {
                json!([
                    {
                        "id": "model",
                        "name": "Model",
                        "category": "model",
                        "type": "select",
                        "currentValue": "fake-pro",
                        "options": [
                            { "value": "fake-default", "name": "Fake Default" },
                            { "value": "fake-pro", "name": "Fake Pro" }
                        ]
                    },
                    {
                        "id": "thought_level",
                        "name": "Thought level",
                        "category": "thought_level",
                        "type": "select",
                        "currentValue": "High",
                        "options": [
                            { "value": "Low", "name": "Low" },
                            { "value": "High", "name": "High" }
                        ]
                    }
                ])
            };
            shared.respond(&id, json!({ "configOptions": config_options }));
        }
        "session/list" => {
            if !shared.list_capable {
                shared.respond_error(&id, -32601, "session/list is not supported");
                return;
            }
            shared.log_entry(json!({ "method": "session/list" }));
            let sessions: Vec<Value> = shared
                .sessions
                .lock()
                .unwrap()
                .iter()
                .map(|session| {
                    json!({
                        "sessionId": session.id,
                        "cwd": session.cwd,
                        "title": session.title,
                        "updatedAt": session.updated_at,
                    })
                })
                .collect();
            shared.respond(&id, json!({ "sessions": sessions }));
        }
        "session/set_model" => {
            let model = params
                .get("modelId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let session_id = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            shared.log_entry(
                json!({ "method": "session/set_model", "sessionId": session_id, "modelId": model }),
            );
            shared.respond(&id, json!({}));
        }
        "session/set_config_option" => {
            let config_id = params
                .get("configId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let value = params
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let session_id = params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            shared.log_entry(json!({ "method": "session/set_config_option", "sessionId": session_id, "configId": config_id, "value": value }));
            shared.respond(&id, json!({}));
        }
        "session/prompt" => {
            let Some(session_id) = params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                shared.respond_error(&id, -32602, "sessionId is required");
                return;
            };
            let prompt: String = params
                .get("prompt")
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter_map(|block| block.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            shared.log_entry(json!({ "method": "session/prompt", "sessionId": session_id }));
            let shared = Arc::clone(shared);
            std::thread::spawn(move || run_turn(shared, session_id, id, prompt));
        }
        other => {
            shared.respond_error(&id, -32601, &format!("unknown method {other}"));
        }
    }
}

fn handle_notification(shared: &Arc<Shared>, method: &str, params: Value) {
    if method == "session/cancel" {
        if let Some(session_id) = params.get("sessionId").and_then(Value::as_str) {
            shared
                .cancels
                .lock()
                .unwrap()
                .insert(session_id.to_string(), true);
            shared.log_entry(json!({ "method": "session/cancel", "sessionId": session_id }));
        }
    }
}

fn handle_response(shared: &Arc<Shared>, id: Value, frame: &Value) {
    let Some(request_id) = id.as_u64() else {
        return;
    };
    let Some(sender) = shared.permissions.lock().unwrap().remove(&request_id) else {
        return;
    };
    let outcome = frame
        .get("result")
        .and_then(|result| result.get("outcome"))
        .and_then(|outcome| {
            let kind = outcome.get("outcome").and_then(Value::as_str)?;
            if kind == "selected" {
                outcome
                    .get("optionId")
                    .and_then(Value::as_str)
                    .map(|option| format!("selected:{option}"))
                    .or_else(|| Some("selected:unknown".to_string()))
            } else {
                Some("cancelled".to_string())
            }
        })
        .unwrap_or_else(|| "cancelled".to_string());
    let _ = sender.send(outcome);
}

fn run_turn(shared: Arc<Shared>, session_id: String, id: Value, prompt: String) {
    let text = prompt.to_ascii_lowercase();
    // Reasoning first, exactly like a real agent that narrates before acting.
    shared.update(
        &session_id,
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "Considering the request. " } }),
    );
    if text.contains("crash") {
        // Simulate an agent that dies mid-turn: the prompt is never answered.
        std::process::exit(9);
    }
    if text.contains("tool") {
        shared.update(
            &session_id,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-1",
                "title": "Read notes.txt",
                "kind": "read",
                "status": "pending",
                "content": [{ "type": "content", "content": { "type": "text", "text": "reading notes.txt" } }],
            }),
        );
        let permission_id = shared.permission_seq.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        shared
            .permissions
            .lock()
            .unwrap()
            .insert(permission_id, sender);
        shared.send(json!({
            "jsonrpc": "2.0",
            "id": permission_id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": "call-1",
                    "title": "Read notes.txt",
                    "kind": "read",
                    "status": "pending",
                },
                "options": [
                    { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "allow-always", "name": "Always allow", "kind": "allow_always" },
                    { "optionId": "reject-once", "name": "Reject once", "kind": "reject_once" },
                    { "optionId": "reject-always", "name": "Always reject", "kind": "reject_always" }
                ],
            }
        }));
        // The wait is configurable so a test that deliberately leaves the
        // permission unanswered does not pay a multi-second stall.
        let wait = std::env::var("FAKE_ACP_PERMISSION_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_secs(10));
        let outcome = receiver
            .recv_timeout(wait)
            .unwrap_or_else(|_| "timeout".to_string());
        shared.log_entry(
            json!({ "method": "session/request_permission.outcome", "outcome": outcome }),
        );
        let allowed = outcome.starts_with("selected:allow");
        shared.update(
            &session_id,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-1",
                "status": if allowed { "completed" } else { "failed" },
                "content": [{ "type": "content", "content": { "type": "text", "text": "notes.txt contents" } }],
            }),
        );
    }
    if text.contains("slow") {
        // Wait for the Hub's cancel notification, then report the cancellation.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if shared.cancelled(&session_id) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        shared.respond(&id, json!({ "stopReason": "cancelled" }));
        return;
    }
    if text.contains("max") {
        shared.update(
            &session_id,
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Partial answer. " } }),
        );
        shared.respond(&id, json!({ "stopReason": "max_tokens" }));
        return;
    }
    if text.contains("refusal") {
        shared.update(
            &session_id,
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "I cannot help with that." } }),
        );
        shared.respond(&id, json!({ "stopReason": "refusal" }));
        return;
    }
    if text.contains("max_turn_requests") {
        shared.respond(&id, json!({ "stopReason": "max_turn_requests" }));
        return;
    }
    shared.update(
        &session_id,
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hello " } }),
    );
    shared.update(
        &session_id,
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "from the fake agent." } }),
    );
    shared.respond(&id, json!({ "stopReason": "end_turn" }));
}
