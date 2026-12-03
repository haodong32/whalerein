//! In-process fakes for the adapter tests.
//!
//! They implement the documented wire shapes, not the Node Host plugin:
//! a minimal DSH Web server (launch exchange, unary RPC, stream mux) and a
//! minimal thin plugin (announcement, HMAC handshake, peer handoff, approval
//! receipts). Tests drive them to exercise negotiation, rotation and crashes.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::announce::Announcement;
use crate::channel::{hello_mac, hello_ok_mac};
use crate::paths::{instances_dir, write_private_file};
use crate::protocol::{
    ApprovalNotice, ApprovalReceipt, BridgeFeature, DecisionResult, DecisionWire, WebPeer,
    BRIDGE_PROTOCOL, BRIDGE_VERSION,
};

#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub method: String,
    pub payload: Value,
}

#[derive(Clone, Debug)]
enum QuestionBehavior {
    AcceptCommitSame,
    AcceptCommitDifferent,
    AcceptNoCommit,
    Reject,
}

pub struct FakeDsh {
    pub addr: SocketAddr,
    pub token: String,
    pub state: Arc<FakeDshState>,
}

pub struct FakeDshState {
    pub cookie: Mutex<String>,
    pub sessions: Mutex<Vec<Value>>,
    pub events: Mutex<Vec<Value>>,
    pub runtime_state: Mutex<Value>,
    pub projections: Mutex<Value>,
    pub catalog: Mutex<Value>,
    pub requests: Mutex<Vec<RecordedRequest>>,
    pub ws_frames: Mutex<Vec<Value>>,
    pub follow_frames: Mutex<Vec<Value>>,
    pub connect_tokens: Mutex<Vec<String>>,
    pub interactions: Mutex<Vec<String>>,
    pub open_streams: AtomicUsize,
    /// Number of `session/follow` openings, and whether the fake keeps the
    /// follow socket open after replaying its scripted frames.
    follow_opens: AtomicUsize,
    follow_hold_open: AtomicBool,
    /// Endpoint overrides and failures let tests drive every Host branch
    /// without teaching the fake product-specific behavior.
    results: Mutex<HashMap<String, Value>>,
    failures: Mutex<HashMap<String, (String, String)>>,
    question: Mutex<QuestionBehavior>,
    seen_answer: Mutex<Option<Value>>,
}

impl FakeDsh {
    pub async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let token = "launch-token-test".to_string();
        let state = Arc::new(FakeDshState {
            cookie: Mutex::new("whalerein_session=test-cookie".into()),
            sessions: Mutex::new(vec![json!({
                "sessionId": "s1",
                "updatedAt": 1000,
                "cwd": "/workspace",
                "blank": false,
                "running": false,
                "projections": {"kind": "sequenced", "asOfSeq": 3, "values": {"title": "First session"}},
            })]),
            events: Mutex::new(vec![
                json!({"type":"event","event":{"type":"user/message","seq":1,"time":1,"data":{"id":"m1","role":"user","source":{"kind":"user"},"content":[{"type":"text","text":"hello"}]}}}),
                json!({"type":"event","event":{"type":"assistant/message","seq":2,"time":2,"data":{"turn":1,"step":1,"message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"hi"}]}}}}),
                json!({"type":"event","event":{"type":"turn/start","seq":3,"time":3,"data":{"turn":1}}}),
                json!({"type":"event","event":{"type":"user/message","seq":4,"time":4,"data":{"id":"m4","role":"user","source":{"kind":"user"},"content":[{"type":"text","text":"second"}]}}}),
                json!({"type":"event","event":{"type":"assistant/message","seq":5,"time":5,"data":{"turn":1,"step":1,"message":{"id":"m5","role":"assistant","content":[{"type":"text","text":"second reply"}]}}}}),
                json!({"type":"event","event":{"type":"approval/decided","seq":6,"time":6,"data":{"id":"audit-1","outcome":"allowed-once"}}}),
            ]),
            runtime_state: Mutex::new(json!({
                "cursor": 6,
                "active": true,
                "running": false,
                "queue": [{"id":"q1","placement":"queued","content":[{"type":"text","text":"queued text"}]}],
                "pendingInput": [],
            })),
            projections: Mutex::new(json!({
                "kind": "sequenced",
                "values": {
                    "modelSelection": {"next": {"provider": "deepseek", "model": "chat", "reasoningEffort": "high"}},
                    "userQuestions": {"active": [], "settled": []},
                }
            })),
            catalog: Mutex::new(json!({
                "default": {"provider":"deepseek","model":"chat"},
                "groups": [{
                    "id":"deepseek","name":"DeepSeek",
                    "models":[{"id":"chat","name":"Chat","reasoning":{"efforts":[{"id":"high","name":"High"}],"defaultEffort":"high"}}],
                }],
            })),
            requests: Mutex::new(Vec::new()),
            ws_frames: Mutex::new(Vec::new()),
            follow_frames: Mutex::new(vec![
                json!({"type":"snapshot","header":{"id":"s1"},"cursor":6,"records":[],"hasMore":false,"projections":{"asOfSeq":3,"values":{}},"assistantStream":{"revision":1,"activeAttempt":{"attemptId":"a1","startedAfterSeq":2,"turn":1,"step":1,"nextIndex":0,"stream":[]}}}),
                json!({"type":"assistant-stream","frame":{"type":"start","attemptId":"a1","revision":1,"startedAfterSeq":2,"turn":1,"step":1}}),
                json!({"type":"assistant-stream","frame":{"type":"chunk","attemptId":"a1","revision":1,"index":0,"time":4,"chunk":{"type":"text-delta","text":"preview"}}}),
                json!({"type":"event","event":{"type":"assistant/message","seq":7,"time":7,"data":{"turn":1,"step":1,"message":{"id":"m3","role":"assistant","content":[{"type":"text","text":"final"}]}}}}),
            ]),
            connect_tokens: Mutex::new(Vec::new()),
            interactions: Mutex::new(Vec::new()),
            open_streams: AtomicUsize::new(0),
            follow_opens: AtomicUsize::new(0),
            follow_hold_open: AtomicBool::new(false),
            results: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
            question: Mutex::new(QuestionBehavior::AcceptCommitSame),
            seen_answer: Mutex::new(None),
        });
        let server_state = state.clone();
        let server_token = token.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = server_state.clone();
                let token = server_token.clone();
                tokio::spawn(async move {
                    handle_http(stream, state, token).await;
                });
            }
        });
        Self { addr, token, state }
    }

    pub fn rotate_cookie(&self, value: &str) {
        *self.state.cookie.lock().unwrap() = value.to_string();
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn url_with_token(&self) -> String {
        format!("http://{}/?token={}", self.addr, self.token)
    }

    pub fn question_behavior(&self, behavior: &str) {
        let value = match behavior {
            "different" => QuestionBehavior::AcceptCommitDifferent,
            "no-commit" => QuestionBehavior::AcceptNoCommit,
            "reject" => QuestionBehavior::Reject,
            _ => QuestionBehavior::AcceptCommitSame,
        };
        *self.state.question.lock().unwrap() = value;
    }

    /// Keep a `session/follow` stream open after its scripted frames instead
    /// of ending it, so a test can observe a genuinely idle live watch.
    pub fn hold_follow_open(&self, hold: bool) {
        self.state.follow_hold_open.store(hold, Ordering::SeqCst);
    }

    /// Follow streams opened since this fake started.
    pub fn follow_opens(&self) -> usize {
        self.state.follow_opens.load(Ordering::SeqCst)
    }

    pub fn set_events(&self, events: Vec<Value>) {
        *self.state.events.lock().unwrap() = events;
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.requests.lock().unwrap().clone()
    }

    pub fn ws_frames(&self) -> Vec<Value> {
        self.state.ws_frames.lock().unwrap().clone()
    }

    /// Return a fixed result for one endpoint instead of its scripted behavior.
    pub fn set_result(&self, endpoint: &str, value: Value) {
        self.state
            .results
            .lock()
            .unwrap()
            .insert(endpoint.to_string(), value);
    }

    /// Make one endpoint fail with an RPC error envelope.
    pub fn fail_rpc(&self, endpoint: &str, code: &str, message: &str) {
        self.state.failures.lock().unwrap().insert(
            endpoint.to_string(),
            (code.to_string(), message.to_string()),
        );
    }
}

async fn handle_http(mut stream: TcpStream, state: Arc<FakeDshState>, token: String) {
    let Some(head) = read_head(&mut stream).await else {
        return;
    };
    let request_line = head.lines().next().unwrap_or_default().to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    for line in head.lines().skip(1) {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let body_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; body_length];
    if body_length > 0 && stream.read_exact(&mut body).await.is_err() {
        return;
    }

    if headers
        .get("upgrade")
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
    {
        ws_upgrade(stream, &headers, state).await;
        return;
    }

    if method == "GET" && target.starts_with("/connect") {
        let query = target
            .split_once('?')
            .map(|(_, query)| query)
            .unwrap_or_default();
        let mut token_value = None;
        let mut interactions = None;
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                if key == "token" {
                    token_value = Some(value.to_string());
                }
                if key == "interactions" {
                    interactions = Some(value.to_string());
                }
            }
        }
        state
            .connect_tokens
            .lock()
            .unwrap()
            .push(token_value.clone().unwrap_or_default());
        if let Some(interactions) = interactions {
            state.interactions.lock().unwrap().push(interactions);
        }
        if token_value.as_deref() == Some(token.as_str()) {
            let cookie = state.cookie.lock().unwrap().clone();
            let response = format!(
                "HTTP/1.1 302 Found\r\nlocation: ./api/remote.mux\r\nset-cookie: {}; Path=/; HttpOnly; SameSite=Strict\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                cookie
            );
            let _ = stream.write_all(response.as_bytes()).await;
        } else {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
        }
        return;
    }

    if method == "POST" && target.starts_with("/api/") {
        let cookie = state.cookie.lock().unwrap().clone();
        let cookie_ok = headers
            .get("cookie")
            .is_some_and(|value| value.contains(&cookie));
        if !cookie_ok {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
            return;
        }
        let endpoint = target.trim_start_matches("/api/").to_string();
        let envelope: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let payload = envelope
            .get("payload")
            .and_then(|payload| payload.get("args"))
            .cloned()
            .unwrap_or(Value::Null);
        let rpc_id = envelope
            .get("rpcId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        state.requests.lock().unwrap().push(RecordedRequest {
            method: endpoint.clone(),
            payload: payload.clone(),
        });
        let result = dispatch(&state, &endpoint, payload);
        let body = match result {
            Ok(value) => {
                json!({"type":"server-response","rpcId":rpc_id,"result":{"ok":true,"value":value}})
            }
            Err((code, message)) => json!({
                "type":"server-response",
                "rpcId":rpc_id,
                "result":{"ok":false,"error":{"code":code,"message":message,"details":{}}}
            }),
        };
        let text = serde_json::to_string(&body).unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            text.len(),
            text
        );
        let _ = stream.write_all(response.as_bytes()).await;
        return;
    }

    let _ = stream
        .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        .await;
}

fn dispatch(
    state: &FakeDshState,
    endpoint: &str,
    payload: Value,
) -> Result<Value, (String, String)> {
    if let Some((code, message)) = state.failures.lock().unwrap().get(endpoint).cloned() {
        return Err((code, message));
    }
    if let Some(value) = state.results.lock().unwrap().get(endpoint).cloned() {
        return Ok(value);
    }
    match endpoint {
        "session/list" => {
            let sessions = state.sessions.lock().unwrap().clone();
            Ok(json!({"items": sessions}))
        }
        "session/modelCatalog" => Ok(state.catalog.lock().unwrap().clone()),
        "session/events" => {
            let request = payload.get("request").cloned().unwrap_or(Value::Null);
            let before = request.get("beforeSeq").and_then(Value::as_i64);
            let through = request.get("throughSeq").and_then(Value::as_i64);
            let limit = request
                .get("maxMessages")
                .and_then(Value::as_u64)
                .unwrap_or(50) as usize;
            let events = state.events.lock().unwrap();
            let mut candidates: Vec<&Value> = events
                .iter()
                .filter(|record| {
                    let seq = record
                        .get("event")
                        .and_then(|event| event.get("seq"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    through.is_none_or(|cut| seq <= cut) && before.is_none_or(|cut| seq < cut)
                })
                .collect();
            let has_more = candidates.len() > limit;
            if candidates.len() > limit {
                candidates = candidates.split_off(candidates.len() - limit);
            }
            let cursor = through.unwrap_or_else(|| {
                events
                    .iter()
                    .filter_map(|record| record.get("event")?.get("seq")?.as_i64())
                    .max()
                    .unwrap_or(0)
            });
            Ok(json!({
                "records": candidates,
                "hasMore": has_more,
                "cursor": cursor,
            }))
        }
        "session/state" => Ok(state.runtime_state.lock().unwrap().clone()),
        "session/create" => {
            let request = payload.get("request").cloned().unwrap_or(Value::Null);
            let session = request
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("new-session")
                .to_string();
            Ok(json!({"sessionId": session}))
        }
        "session/projections" => Ok(state.projections.lock().unwrap().clone()),
        "session/prompt" => {
            let request = payload.get("request").cloned().unwrap_or(Value::Null);
            if request.get("requestId").and_then(Value::as_str).is_none() {
                return Err(("gateway/input-invalid".into(), "requestId required".into()));
            }
            Ok(json!({"accepted": true}))
        }
        "session/cancel" => Ok(json!({"accepted": true})),
        "session/fork" => Ok(json!({"sessionId": "child-session"})),
        "session/selectModel" => {
            let request = payload.get("request").cloned().unwrap_or(Value::Null);
            Ok(json!({"selected": {
                "provider": request.get("provider"),
                "model": request.get("model"),
                "reasoningEffort": request.get("reasoningEffort"),
            }}))
        }
        "session/updateQueue" => Ok(json!({"accepted": true})),
        "session/wait" => Ok(json!({
            "reason": "idle",
            "state": {"cursor": 3, "active": true, "running": false, "queue": [], "pendingInput": []},
            "output": {"records": [], "truncated": false},
        })),
        "userQuestions/answer" => {
            let call_id = payload
                .get("callId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let answer = payload.get("answer").cloned().unwrap_or(Value::Null);
            *state.seen_answer.lock().unwrap() = Some(answer.clone());
            match &*state.question.lock().unwrap() {
                QuestionBehavior::Reject => Ok(Value::Bool(false)),
                QuestionBehavior::AcceptNoCommit => Ok(Value::Bool(true)),
                behavior => {
                    let answers = answer.get("answers").cloned().unwrap_or_else(|| json!([]));
                    let committed = if matches!(behavior, QuestionBehavior::AcceptCommitDifferent) {
                        let mut items = answers.as_array().cloned().unwrap_or_default();
                        for item in &mut items {
                            if let Some(object) = item.as_object_mut() {
                                object.insert("selected".into(), json!(["Different"]));
                                object.insert("custom".into(), Value::Null);
                            }
                        }
                        Value::Array(items)
                    } else {
                        answers
                    };
                    let mut projections = state.projections.lock().unwrap();
                    projections["values"]["userQuestions"] = json!({
                        "active": [],
                        "settled": [{"callId": call_id, "answers": committed}],
                    });
                    Ok(Value::Bool(true))
                }
            }
        }
        other => Err((
            "gateway/method-unavailable".into(),
            format!("unsupported endpoint {other}"),
        )),
    }
}

async fn ws_upgrade(
    mut stream: TcpStream,
    headers: &HashMap<String, String>,
    state: Arc<FakeDshState>,
) {
    let Some(key) = headers.get("sec-websocket-key") else {
        return;
    };
    let accept = derive_accept_key(key.as_bytes());
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-accept: {accept}\r\n\r\n"
    );
    if stream.write_all(response.as_bytes()).await.is_err() {
        return;
    }
    let mut socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
    state.open_streams.fetch_add(1, Ordering::SeqCst);
    while let Some(message) = socket.next().await {
        let Ok(Message::Text(text)) = message else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        state.ws_frames.lock().unwrap().push(value.clone());
        match value.get("type").and_then(Value::as_str) {
            Some("open") => {
                let stream_id = value
                    .get("streamId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let endpoint = value
                    .get("endpoint")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if endpoint == "session/follow" {
                    state.follow_opens.fetch_add(1, Ordering::SeqCst);
                    let frames = state.follow_frames.lock().unwrap().clone();
                    for frame in frames {
                        let item = json!({"type":"item","streamId":stream_id,"value":frame});
                        let _ = socket.send(Message::Text(item.to_string().into())).await;
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    if !state.follow_hold_open.load(Ordering::SeqCst) {
                        let _ = socket
                            .send(Message::Text(
                                json!({"type":"end","streamId":stream_id})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                } else {
                    let _ = socket
                        .send(Message::Text(
                            json!({"type":"error","streamId":stream_id,"error":{"code":"gateway/method-unavailable","message":"unsupported stream","details":{}}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
            }
            Some("cancel") => {}
            _ => {}
        }
    }
}

async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 64 * 1024 {
            return None;
        }
        let read = stream.read(&mut byte).await.ok()?;
        if read == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    String::from_utf8(head).ok()
}

// ---------------------------------------------------------------------------
// Fake thin plugin
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FakePluginOptions {
    pub protocol: u32,
    pub bridge_version: String,
    pub dsh_version: String,
    pub features: Vec<BridgeFeature>,
    pub enrollment_hub: Option<String>,
    pub reject_mac: bool,
}

impl Default for FakePluginOptions {
    fn default() -> Self {
        Self {
            protocol: BRIDGE_PROTOCOL,
            bridge_version: BRIDGE_VERSION.into(),
            dsh_version: "0.2.2-rc.1".into(),
            features: BridgeFeature::ALL.to_vec(),
            enrollment_hub: None,
            reject_mac: false,
        }
    }
}

pub struct FakePluginState {
    pub web_peer: Mutex<Option<WebPeer>>,
    pub approvals: Mutex<Vec<ApprovalNotice>>,
    pub decision_result: Mutex<Option<DecisionResult>>,
    pub events: broadcast::Sender<Value>,
    /// Cutting this channel closes every open bridge socket, which simulates a
    /// bridge that dropped a long-lived subscription without restarting.
    pub cuts: broadcast::Sender<()>,
    pub decided: Mutex<Vec<(String, String, i64, DecisionWire)>>,
    pub revoked: AtomicUsize,
    pub enrollments: Mutex<Vec<String>>,
    pub attachment_opens: Mutex<Vec<Value>>,
}

pub struct FakePlugin {
    pub home: PathBuf,
    pub profile: String,
    pub instance: String,
    pub secret: String,
    pub state: Arc<FakePluginState>,
}

impl FakePlugin {
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        home: &Path,
        profile: &str,
        registration: &str,
        instance: &str,
        dsh: &FakeDsh,
        options: FakePluginOptions,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let secret = "ab".repeat(32);
        let (events, _) = broadcast::channel(32);
        let (cuts, _) = broadcast::channel(8);
        let state = Arc::new(FakePluginState {
            web_peer: Mutex::new(Some(WebPeer {
                url: dsh.url_with_token(),
                origin: dsh.origin(),
                profile: profile.into(),
                instance_id: instance.into(),
                registration_id: registration.into(),
                bridge_version: options.bridge_version.clone(),
                dsh_version: options.dsh_version.clone(),
            })),
            approvals: Mutex::new(Vec::new()),
            decision_result: Mutex::new(None),
            events,
            cuts,
            decided: Mutex::new(Vec::new()),
            revoked: AtomicUsize::new(0),
            enrollments: Mutex::new(Vec::new()),
            attachment_opens: Mutex::new(Vec::new()),
        });
        let server_state = state.clone();
        let server_registration = registration.to_string();
        let server_instance = instance.to_string();
        let server_profile = profile.to_string();
        let server_secret = secret.clone();
        let opts = options.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = server_state.clone();
                let registration = server_registration.clone();
                let instance = server_instance.clone();
                let profile = server_profile.clone();
                let secret = server_secret.clone();
                let opts = opts.clone();
                tokio::spawn(async move {
                    serve_plugin(
                        stream,
                        state,
                        &registration,
                        &instance,
                        &profile,
                        &secret,
                        opts,
                    )
                    .await;
                });
            }
        });

        let announcement = Announcement {
            protocol: options.protocol,
            bridge_version: options.bridge_version,
            build_id: None,
            dsh_version: options.dsh_version,
            profile: profile.into(),
            registration_id: registration.into(),
            instance_id: instance.into(),
            pid: std::process::id(),
            started_at_unix_ms: crate::connection::now_unix_ms(),
            addr: addr.to_string(),
            features: options
                .features
                .iter()
                .map(|f| {
                    serde_json::to_string(f)
                        .unwrap()
                        .trim_matches('"')
                        .to_string()
                })
                .collect(),
        };
        let paths = crate::paths::instances_dir(home);
        write_private_file(
            &paths.join(format!("{profile}-{instance}.json")),
            serde_json::to_vec(&announcement).unwrap().as_slice(),
        )
        .unwrap();
        write_private_file(
            &paths.join(format!("{profile}-{instance}.secret")),
            format!("{secret}\n").as_bytes(),
        )
        .unwrap();
        Self {
            home: home.to_path_buf(),
            profile: profile.into(),
            instance: instance.into(),
            secret,
            state,
        }
    }

    pub fn set_web_peer(&self, peer: WebPeer) {
        *self.state.web_peer.lock().unwrap() = Some(peer);
    }

    /// Close every bridge socket without stopping the fake bridge.
    pub fn cut_connections(&self) {
        let _ = self.state.cuts.send(());
    }

    pub fn add_approval(&self, notice: ApprovalNotice) {
        self.state.approvals.lock().unwrap().push(notice.clone());
        let event = json!({"event":"approval_requested","request":notice});
        let _ = self.state.events.send(event);
    }

    pub fn set_decision(&self, result: DecisionResult) {
        *self.state.decision_result.lock().unwrap() = Some(result);
    }

    pub fn decided(&self) -> Vec<(String, String, i64, DecisionWire)> {
        self.state.decided.lock().unwrap().clone()
    }

    /// References forwarded to the plugin by `attachment_open`.
    pub fn attachment_opens(&self) -> Vec<Value> {
        self.state.attachment_opens.lock().unwrap().clone()
    }

    pub fn announcement_path(&self) -> PathBuf {
        instances_dir(&self.home).join(format!("{}-{}.json", self.profile, self.instance))
    }

    pub fn remove_announcement(&self) {
        let _ = std::fs::remove_file(self.announcement_path());
        let _ = std::fs::remove_file(
            instances_dir(&self.home).join(format!("{}-{}.secret", self.profile, self.instance)),
        );
    }
}

async fn serve_plugin(
    stream: TcpStream,
    state: Arc<FakePluginState>,
    registration: &str,
    instance: &str,
    profile: &str,
    secret: &str,
    options: FakePluginOptions,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    let hello: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let protocol = hello.get("protocol").and_then(Value::as_u64).unwrap_or(0) as u32;
    let hub_id = hello
        .get("hub_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let nonce = hello
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let secret_bytes = hex::decode(secret).unwrap_or_default();
    let expected = hello_mac(&secret_bytes, protocol, &hub_id, &nonce);
    let rejected = options.reject_mac
        || protocol != options.protocol
        || hello.get("mac").and_then(Value::as_str) != Some(expected.as_str())
        || options
            .enrollment_hub
            .as_deref()
            .is_some_and(|enrolled| enrolled != hub_id);
    if rejected {
        let error = json!({"type":"error","code":"rejected","message":"binding rejected"});
        let _ = write_half
            .write_all(format!("{}\n", error).as_bytes())
            .await;
        return;
    }
    state.enrollments.lock().unwrap().push(hub_id.clone());
    let server_mac = hello_ok_mac(
        &secret_bytes,
        options.protocol,
        &hub_id,
        &nonce,
        registration,
        instance,
    );
    let hello_ok = json!({
        "type":"hello_ok",
        "protocol":options.protocol,
        "server_mac":server_mac,
        "registration_id":registration,
        "instance_id":instance,
        "profile":profile,
        "bridge_version":options.bridge_version,
        "dsh_version":options.dsh_version,
        "pid":std::process::id(),
        "started_at_unix_ms":crate::connection::now_unix_ms(),
        "features":options.features,
        "enrolled":true,
    });
    if write_half
        .write_all(format!("{}\n", hello_ok).as_bytes())
        .await
        .is_err()
    {
        return;
    }
    let mut subscriber = state.events.subscribe();
    let mut cuts = state.cuts.subscribe();
    let mut next_id = 1u64;
    loop {
        line.clear();
        tokio::select! {
            _ = cuts.recv() => break,
            read = reader.read_line(&mut line) => {
                if read.unwrap_or(0) == 0 { break; }
                let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if request.get("type").and_then(Value::as_str) != Some("request") { break; }
                let id = request.get("id").and_then(Value::as_u64).unwrap_or(next_id);
                next_id = next_id.max(id + 1);
                let op = request.get("op").and_then(Value::as_str).unwrap_or_default();
                let response = match op {
                    "web_peer" => {
                        let peer = state.web_peer.lock().unwrap().clone();
                        match peer {
                            Some(peer) => json!({"type":"response","id":id,"ok":true,"result":peer}),
                            None => json!({"type":"response","id":id,"ok":false,"error":{"code":"not_ready","message":"no peer"}}),
                        }
                    }
                    "approvals_list" => json!({
                        "type":"response","id":id,"ok":true,
                        "result":state.approvals.lock().unwrap().clone(),
                    }),
                    "approvals_decide" => {
                        let native_id = request.get("native_id").and_then(Value::as_str).unwrap_or_default().to_string();
                        let guard = request.get("native_guard").and_then(Value::as_str).unwrap_or_default().to_string();
                        let version = request.get("version").and_then(Value::as_i64).unwrap_or(0);
                        let decision = serde_json::from_value(request.get("decision").cloned().unwrap_or(Value::Null))
                            .unwrap_or(DecisionWire::Approve);
                        state.decided.lock().unwrap().push((native_id.clone(), guard.clone(), version, decision));
                        let forced = state.decision_result.lock().unwrap().take();
                        let result = forced.unwrap_or_else(|| {
                            DecisionResult::Confirmed {
                                receipt: ApprovalReceipt {
                                    native_id,
                                    decision,
                                    winner: "phone".into(),
                                    settled_at_unix_ms: crate::connection::now_unix_ms(),
                                    request_version: version,
                                    request_guard: guard,
                                    plugin_instance: instance.into(),
                                    audit_id: Some("audit-1".into()),
                                    receipt_id: "receipt-1".into(),
                                },
                            }
                        });
                        json!({"type":"response","id":id,"ok":true,"result":result})
                    }
                    "subscribe_approvals" => json!({"type":"response","id":id,"ok":true,"result":{"subscribed":true}}),
                    "attachment_open" => {
                        let reference = request
                            .get("attachment")
                            .and_then(Value::as_str)
                            .and_then(|encoded| serde_json::from_str::<Value>(encoded).ok())
                            .unwrap_or(Value::Null);
                        state
                            .attachment_opens
                            .lock()
                            .unwrap()
                            .push(reference.clone());
                        json!({
                            "type":"response","id":id,"ok":true,
                            "result": {
                                "handle": format!("handle-{id}"),
                                "media_type": reference.get("mediaType").and_then(Value::as_str).unwrap_or_default(),
                                "name": reference.get("name").and_then(Value::as_str).unwrap_or_default(),
                                "size": reference.get("bytes").and_then(Value::as_u64).unwrap_or_default(),
                            }
                        })
                    }
                    "revoke" => {
                        state.revoked.fetch_add(1, Ordering::SeqCst);
                        json!({"type":"response","id":id,"ok":true,"result":{"revoked":true}})
                    }
                    "ping" => json!({"type":"response","id":id,"ok":true,"result":{"ok":true}}),
                    _ => json!({"type":"response","id":id,"ok":false,"error":{"code":"unsupported","message":"unsupported"}}),
                };
                if write_half
                    .write_all(format!("{}\n", response).as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
            event = subscriber.recv() => {
                if let Ok(event) = event {
                    let frame = json!({"type":"event","event":event});
                    if write_half.write_all(format!("{}\n", frame).as_bytes()).await.is_err() { break; }
                }
            }
        }
    }
    let _ = write_half.shutdown().await;
}
