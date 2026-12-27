#![cfg(any(unix, windows))]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeServer;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use whalerein_hub::{
    AdapterError, AgentAdapter, Completeness, CreateRequest, Decision, ExecutionOutcome,
    HistoryCursor, InputImage, Interests, MessageReplyEvidence, NativeAttachmentRef, NativeCommand,
    NativeSessionId, NativeTurnId, QuestionAnswer, RejectCode, SourceEvent, TurnInput,
};

use crate::adapter::{AppServerState, DshAdapter, DshConfig};
use crate::connection::DshConnection;
use crate::discovery::connect;
#[cfg(unix)]
use crate::discovery::instances;
use crate::paths::PLUGIN_PACKAGE;
use crate::protocol::MAX_FRAME_BYTES;

const PROFILE_ID: &str = "11111111111111111111111111111111";
const INCARNATION: &str = "22222222222222222222222222222222";
const SECOND: &str = "33333333333333333333333333333333";

struct TestHome {
    _temp: tempfile::TempDir,
    run: PathBuf,
    home: PathBuf,
    profile: PathBuf,
}

impl TestHome {
    fn new() -> Self {
        // Match the production short-directory requirement regardless of TMPDIR.
        #[cfg(unix)]
        let temp = tempfile::Builder::new()
            .prefix("wr-dsh-")
            .tempdir_in("/tmp")
            .unwrap();
        #[cfg(windows)]
        let temp = tempfile::tempdir().unwrap();
        let base = crate::paths::canonical_profile_path(temp.path()).unwrap();
        let run = base.join("run");
        #[cfg(unix)]
        {
            std::fs::create_dir(&run).unwrap();
            permissions(&run, 0o700);
        }
        #[cfg(windows)]
        dsh_app_server_pipe::OwnerAccess::current()
            .unwrap()
            .ensure_directory(&run)
            .unwrap();
        let home = base.join("dsh").join("custom");
        let profile = home.join("profiles").join("work");
        std::fs::create_dir_all(profile.join("run")).unwrap();
        std::fs::write(profile.join("run").join("profile-id"), PROFILE_ID).unwrap();
        Self {
            _temp: temp,
            run,
            home,
            profile,
        }
    }

    fn config(&self) -> DshConfig {
        let mut config = DshConfig::new(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../host/plugins/dsh-app-server"),
        )
        .with_dsh_home(&self.home);
        config.bundle_cache = Some(self.home.join("cache"));
        config
    }

    fn adapter(&self) -> DshAdapter {
        DshAdapter::with_runtime(self.config(), Some(self.run.clone())).unwrap()
    }

    #[cfg(unix)]
    fn endpoint_id(&self, incarnation: &str) -> String {
        format!("12345678-{}", &incarnation[..8])
    }

    #[cfg(windows)]
    fn endpoint_id(&self, incarnation: &str) -> String {
        use sha2::{Digest, Sha256};

        let scope = hex::encode(Sha256::digest(self.run.as_os_str().as_encoded_bytes()));
        format!("{}-{}", &scope[..8], &incarnation[..8])
    }

    #[cfg(unix)]
    fn endpoint_path(&self, incarnation: &str) -> PathBuf {
        self.run
            .join(format!("{}.sock", self.endpoint_id(incarnation)))
    }

    #[cfg(windows)]
    fn endpoint_path(&self, incarnation: &str) -> PathBuf {
        self.run
            .join(format!("{}.pipe", self.endpoint_id(incarnation)))
    }

    #[cfg(unix)]
    fn endpoint(&self, incarnation: &str) -> String {
        format!("unix://{}", self.endpoint_path(incarnation).display())
    }

    #[cfg(windows)]
    fn endpoint(&self, incarnation: &str) -> String {
        format!("pipe://{}", self.endpoint_id(incarnation))
    }

    #[cfg(unix)]
    fn listen(&self, incarnation: &str) -> FixtureListener {
        let path = self.endpoint_path(incarnation);
        let listener = UnixListener::bind(&path).unwrap();
        permissions(&path, 0o600);
        FixtureListener(listener)
    }

    #[cfg(windows)]
    fn listen(&self, incarnation: &str) -> FixtureListener {
        let name = format!(
            "{}{}",
            dsh_app_server_pipe::PIPE_BASE,
            self.endpoint_id(incarnation)
        );
        let owner = dsh_app_server_pipe::OwnerAccess::current().unwrap();
        let listener = owner.create_pipe(&name, true).unwrap();
        owner
            .publish_pointer(&self.endpoint_path(incarnation), &name)
            .unwrap();
        FixtureListener { listener, name }
    }

    fn previous_installed(&self) {
        let path = self
            .profile
            .join("node_modules")
            .join("@whalerein")
            .join(concat!("hub-dsh", "-bridge"));
        std::fs::create_dir_all(path).unwrap();
    }

    fn dsh_script(&self, unix: &str, windows: &str) -> PathBuf {
        let (name, source) = if cfg!(windows) {
            ("fixture-dsh.cmd", windows.replace('\n', "\r\n"))
        } else {
            ("fixture-dsh", unix.to_owned())
        };
        let path = self.home.join(name);
        std::fs::write(&path, source).unwrap();
        #[cfg(unix)]
        permissions(&path, 0o700);
        path
    }

    fn package_installed(&self) {
        let path = self.profile.join("node_modules").join(PLUGIN_PACKAGE);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("package.json"),
            br#"{"name":"@whalerein/dsh-app-server","version":"9.8.7","dshAppServerProtocol":1}"#,
        )
        .unwrap();
    }

    fn serve(&self, incarnation: &'static str) -> JoinHandle<()> {
        self.serve_with(incarnation, true)
    }

    /// Serve a legacy App Server that predates `session.history_before_seq`.
    fn serve_legacy_history(&self, incarnation: &'static str) -> JoinHandle<()> {
        self.serve_with(incarnation, false)
    }

    fn serve_with(&self, incarnation: &'static str, history_window: bool) -> JoinHandle<()> {
        let mut listener = self.listen(incarnation);
        let mut hello = json!({
            "protocol_version": 1, "server_version": "9.8.7", "dsh_version": "fixture",
            "profile": "work", "profile_id": PROFILE_ID, "profile_dir": self.profile,
            "dsh_home": self.home, "incarnation_id": incarnation,
            "capabilities": [
                "session.list", "session.create", "session.history", "session.history_forward", "session.history_before_seq", "session.state", "session.watch",
                "session.send", "session.cancel", "session.fork", "session.wait", "session.wait_state",
                "session.cancel_wait", "session.wait_ids", "model.read", "model.list", "model.select", "queue.read",
                "queue.update", "question.list", "question.answer", "question.cancel",
                "question.answer_admission", "question.list_stamp", "question.abort_answer", "question.content",
                "approval.list", "approval.subscribe", "approval.decide", "attachment.open",
                "attachment.pull", "attachment.close"
            ],
            "features": {
                "live_text": true, "live_reasoning": true, "tool_activity": true,
                "conversation_notices": true, "attachments": true
            }
        });
        if !history_window {
            if let Some(capabilities) = hello["capabilities"].as_array_mut() {
                capabilities
                    .retain(|capability| capability.as_str() != Some("session.history_before_seq"));
            }
        }
        tokio::spawn(async move {
            while let Some(socket) = listener.accept().await {
                tokio::spawn(serve_client(socket, hello.clone()));
            }
        })
    }
}

#[cfg(unix)]
struct FixtureListener(UnixListener);

#[cfg(unix)]
impl FixtureListener {
    async fn accept(&mut self) -> Option<UnixStream> {
        self.0.accept().await.ok().map(|(socket, _)| socket)
    }
}

#[cfg(windows)]
struct FixtureListener {
    listener: NamedPipeServer,
    name: String,
}

#[cfg(windows)]
impl FixtureListener {
    async fn accept(&mut self) -> Option<NamedPipeServer> {
        self.listener.connect().await.ok()?;
        let next = dsh_app_server_pipe::OwnerAccess::current()
            .unwrap()
            .create_pipe(&self.name, false)
            .unwrap();
        Some(std::mem::replace(&mut self.listener, next))
    }
}

#[cfg(unix)]
fn permissions(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), value: Value) {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
}

async fn send_watch_event(
    writer: &mut (impl AsyncWrite + Unpin),
    watch_id: &str,
    session_id: &str,
    seq: i64,
    event: Value,
) {
    send(
        writer,
        json!({
            "jsonrpc": "2.0",
            "method": "session.event",
            "params": {
                "watch_id": watch_id,
                "session_id": session_id,
                "seq": seq,
                "event": event,
            }
        }),
    )
    .await;
}

/// Script one native watch turn with the same frame order the DSH App Server
/// produces: opening snapshot, `turn/start`, assistant-stream frames, the
/// durable settlement, and the authoritative `turn/end`.
async fn send_turn_outcome_fixture(
    writer: &mut (impl AsyncWrite + Unpin),
    watch_id: &str,
    session_id: &str,
    outcome: &str,
) {
    send_watch_event(
        writer,
        watch_id,
        session_id,
        1,
        json!({"type": "snapshot", "cursor": 1, "records": []}),
    )
    .await;
    send_watch_event(
        writer,
        watch_id,
        session_id,
        2,
        json!({"type": "event", "event": {"type": "turn/start", "seq": 2, "data": {"turn": 1}}}),
    )
    .await;
    send_watch_event(
        writer,
        watch_id,
        session_id,
        2,
        json!({"type": "assistant-stream", "frame": {
            "type": "start", "attemptId": "attempt-1", "revision": 1, "turn": 1, "step": 1
        }}),
    )
    .await;
    send_watch_event(
        writer,
        watch_id,
        session_id,
        2,
        json!({"type": "assistant-stream", "frame": {
            "type": "chunk", "attemptId": "attempt-1", "revision": 2, "index": 0,
            "chunk": {"type": "text-delta", "index": 0, "text": "partial"}
        }}),
    )
    .await;
    match outcome {
        "failed" => {
            send_watch_event(
                writer,
                watch_id,
                session_id,
                3,
                json!({"type": "event", "event": {
                    "type": "assistant/attempt", "seq": 3, "data": {"turn": 1, "step": 1}
                }}),
            )
            .await;
            send_watch_event(
                writer,
                watch_id,
                session_id,
                3,
                json!({"type": "assistant-stream", "frame": {
                    "type": "end", "attemptId": "attempt-1", "revision": 3, "index": 1,
                    "outcome": {"kind": "committed", "eventType": "assistant/attempt", "seq": 3}
                }}),
            )
            .await;
            send_watch_event(
                writer,
                watch_id,
                session_id,
                4,
                json!({"type": "event", "event": {
                    "type": "turn/end", "seq": 4,
                    "data": {"turn": 1, "reason": {"kind": "error", "error": {"message": "provider unavailable", "code": "UNKNOWN"}}}
                }}),
            )
            .await;
        }
        "interrupted" => {
            send_watch_event(
                writer,
                watch_id,
                session_id,
                3,
                json!({"type": "event", "attempt_id": "attempt-1", "event": {
                    "type": "assistant/message", "seq": 3,
                    "data": {
                        "turn": 1, "step": 1, "interrupted": true,
                        "message": {"id": "a-interrupted", "content": [{"type": "text", "text": "partial"}]}
                    }
                }}),
            )
            .await;
            send_watch_event(
                writer,
                watch_id,
                session_id,
                3,
                json!({"type": "assistant-stream", "frame": {
                    "type": "end", "attemptId": "attempt-1", "revision": 3, "index": 1,
                    "outcome": {"kind": "committed", "eventType": "assistant/message", "seq": 3}
                }}),
            )
            .await;
            send_watch_event(
                writer,
                watch_id,
                session_id,
                4,
                json!({"type": "event", "event": {
                    "type": "turn/end", "seq": 4,
                    "data": {"turn": 1, "reason": {"kind": "aborted", "reason": {"kind": "user"}}}
                }}),
            )
            .await;
        }
        "completed" => {
            send_watch_event(
                writer,
                watch_id,
                session_id,
                3,
                json!({"type": "event", "attempt_id": "attempt-1", "event": {
                    "type": "assistant/message", "seq": 3,
                    "data": {
                        "turn": 1, "step": 1,
                        "message": {"id": "a-done", "content": [{"type": "text", "text": "partial"}]}
                    }
                }}),
            )
            .await;
            send_watch_event(
                writer,
                watch_id,
                session_id,
                3,
                json!({"type": "assistant-stream", "frame": {
                    "type": "end", "attemptId": "attempt-1", "revision": 3, "index": 1,
                    "outcome": {"kind": "committed", "eventType": "assistant/message", "seq": 3}
                }}),
            )
            .await;
            send_watch_event(
                writer,
                watch_id,
                session_id,
                4,
                json!({"type": "event", "event": {
                    "type": "turn/end", "seq": 4, "data": {"turn": 1, "reason": {"kind": "completed"}}
                }}),
            )
            .await;
        }
        other => panic!("unexpected turn outcome fixture {other}"),
    }
}

fn approval() -> Value {
    json!({
        "approval_id": "permission", "session_id": "session", "tool_name": "fixture",
        "call_id": "call", "reason": "fixture", "guard": "guard-v1", "version": 1,
        "created_at_unix_ms": 1, "expires_at_unix_ms": 9_999_999_999_999i64,
    })
}

fn queue() -> Value {
    json!({
        "items": [{"id":"queue:one","rpcId":"one","placement":"queued","content":[{"type":"text","text":"fixture"}]}],
        "version": "queue-version",
    })
}

fn event() -> Value {
    json!({
        "type":"user/message","seq":1,"time":1,
        "data":{"id":"m1","role":"user","source":{"kind":"user","rpcId":"original"},"content":[{"type":"text","text":"fixture"}]},
    })
}

/// One raw Session event of the oversized-turn fixture. The session is
/// `[older turn][one assistant turn with 1200 events][12 small turns]`, so a
/// reverse read has to cross a turn that is far larger than one raw batch.
fn oversized_turn_history_event(seq: i64) -> Value {
    match seq {
        1 => json!({"type":"user/message","seq":1,"data":{
            "id":"older-prompt","source":{"kind":"user"},
            "content":[{"type":"text","text":"older prompt"}]}}),
        2 => json!({"type":"turn/start","seq":2,"data":{"turn":1}}),
        3 => json!({"type":"assistant/message","seq":3,"data":{"message":{
            "id":"older-reply","content":[{"type":"text","text":"older reply"}]}}}),
        4 => json!({"type":"turn/end","seq":4,"data":{"turn":1}}),
        5 => json!({"type":"user/message","seq":5,"data":{
            "id":"big-prompt","source":{"kind":"user"},
            "content":[{"type":"text","text":"big prompt"}]}}),
        6 => json!({"type":"turn/start","seq":6,"data":{"turn":2}}),
        1_207 => json!({"type":"turn/end","seq":1_207,"data":{"turn":2}}),
        // 12 small turns after the oversized one: every 4 events is one turn.
        1_208..=1_255 => {
            let turn = (seq - 1_208) / 4;
            let position = (seq - 1_208) % 4;
            let number = 3 + turn;
            match position {
                0 => json!({"type":"user/message","seq":seq,"data":{
                    "id":format!("small-{turn}-prompt"),"source":{"kind":"user"},
                    "content":[{"type":"text","text":format!("small prompt {turn}")}]}}),
                1 => json!({"type":"turn/start","seq":seq,"data":{"turn":number}}),
                2 => json!({"type":"assistant/message","seq":seq,"data":{"message":{
                    "id":format!("small-{turn}-reply"),
                    "content":[{"type":"text","text":format!("small reply {turn}")}]}}}),
                _ => json!({"type":"turn/end","seq":seq,"data":{"turn":number}}),
            }
        }
        seq => json!({"type":"assistant/message","seq":seq,"data":{"message":{
            "id":format!("a{seq}"),
            "content":[{"type":"text","text":format!("chunk {seq}")}]}}}),
    }
}

async fn serve_client(socket: impl AsyncRead + AsyncWrite + Unpin, hello: Value) {
    let (reader, mut writer) = tokio::io::split(socket);
    let mut lines = BufReader::new(reader).lines();
    let mut queue_revision = 0;
    let mut pending_waits = std::collections::HashSet::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let request: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["jsonrpc"], "2.0");
        let method = request["method"].as_str().unwrap();
        let params = &request["params"];
        let response = match method {
            "initialize" => {
                assert_eq!(params["protocol_version"], 1);
                hello.clone()
            }
            "ping" => json!({"ok":true,"incarnation_id":hello["incarnation_id"]}),
            "session.list" if params["cursor"] == "next" => json!({"items":[],"complete":true}),
            "session.list" => json!({
                "items":[{"sessionId":"session","updatedAt":123,"cwd":"/fixture","projections":{"values":{"title":"Fixture"}},"needs_confirmation":true}],
                "next_cursor":"next","complete":true,
            }),
            "session.wait_state" if params["session_id"] == "reply-native-input" => {
                json!({"state":{"active":true,"running":true,"queue":[],"pendingInput":["question"]}})
            }
            "session.state" | "session.wait_state" => {
                if params["session_id"] == "cold-queue" {
                    json!({"state":{"active":false,"running":false,"queue":null}})
                } else {
                    json!({"state":{"active":true,"running":true,"turnId":"2"}})
                }
            }
            "session.history" if params["session_id"] == "retry-split-history" => {
                let all = [
                    json!({"type":"user/message","seq":1,"data":{"id":"m1","source":{"kind":"user"},"content":[{"type":"text","text":"prompt"}]}}),
                    json!({"type":"turn/start","seq":2,"data":{"turn":1}}),
                    json!({"type":"llm/retry","seq":3,"data":{"retryId":"r1","turn":1,"step":1}}),
                    json!({"type":"llm/retry","seq":4,"data":{"retryId":"r2","turn":1,"step":1}}),
                    json!({"type":"step/end","seq":5,"data":{"turn":1,"step":1}}),
                    json!({"type":"assistant/message","seq":6,"data":{"message":{"id":"m6","content":[{"type":"text","text":"done"}]}}}),
                ];
                if let Some(after) = params["after_seq"].as_i64() {
                    let events: Vec<_> = all
                        .into_iter()
                        .filter(|event| event["seq"].as_i64().unwrap() > after)
                        .collect();
                    json!({"events":events,"head_seq":6,"has_more":false})
                } else if params["cursor"] == "retry-split-p1" {
                    json!({"events":&all[0..4],"head_seq":6,"has_more":false})
                } else if let Some(before) = params["before_seq"].as_i64() {
                    if before == 6 {
                        // Simulate a native page boundary that still splits seq 5 from seq 3..4.
                        json!({"events":&all[4..5],"head_seq":6,"next_cursor":"retry-split-p1","has_more":true})
                    } else {
                        let events: Vec<_> = all
                            .into_iter()
                            .filter(|event| event["seq"].as_i64().unwrap() < before)
                            .collect();
                        json!({"events":events,"head_seq":6,"has_more":false})
                    }
                } else if let Some(through) = params["through_seq"].as_i64() {
                    let events: Vec<_> = all
                        .into_iter()
                        .filter(|event| event["seq"].as_i64().unwrap() <= through)
                        .collect();
                    json!({"events":events,"head_seq":through,"has_more":false})
                } else {
                    json!({"events":&all[4..6],"head_seq":6,"next_cursor":"retry-split-p1","has_more":true})
                }
            }
            "session.history" if params["session_id"] == "retry-started-split-history" => {
                match params["cursor"].as_str() {
                    None => json!({
                        "events":[
                            {"type":"step/end","seq":4,"data":{"turn":1,"step":1}},
                            {"type":"assistant/message","seq":5,"data":{"message":{"id":"m5","content":[{"type":"text","text":"done"}]}}}
                        ],
                        "head_seq":5,
                        "next_cursor":"retry-started-p2",
                        "has_more":true
                    }),
                    Some("retry-started-p2") => json!({
                        "events":[{"type":"llm/retry-started","seq":3,"data":{"retryId":"r1","turn":1,"step":1}}],
                        "head_seq":5,
                        "next_cursor":"retry-started-p1",
                        "has_more":true
                    }),
                    Some("retry-started-p1") => json!({
                        "events":[
                            {"type":"turn/start","seq":1,"data":{"turn":1}},
                            {"type":"llm/retry","seq":2,"data":{"retryId":"r1","turn":1,"step":1}}
                        ],
                        "head_seq":5,
                        "has_more":false
                    }),
                    _ => unreachable!("unexpected cursor"),
                }
            }
            "session.history" if params["session_id"] == "retry-settled-split-history" => {
                match params["cursor"].as_str() {
                    None => json!({
                        "events":[{"type":"turn/end","seq":4,"data":{"turn":1}}],
                        "head_seq":4,
                        "next_cursor":"retry-settled-p1",
                        "has_more":true
                    }),
                    Some("retry-settled-p1") => json!({
                        "events":[
                            {"type":"turn/start","seq":1,"data":{"turn":1}},
                            {"type":"llm/retry","seq":2,"data":{"retryId":"r1","turn":1,"step":1}},
                            {"type":"step/end","seq":3,"data":{"turn":1,"step":1}}
                        ],
                        "head_seq":4,
                        "has_more":false
                    }),
                    _ => unreachable!("unexpected cursor"),
                }
            }
            "session.history" if params["session_id"] == "projected-history" => {
                let all = [
                    json!({"type":"user/message","seq":1,"data":{"id":"m1","source":{"kind":"user"},"content":[{"type":"text","text":"fixture"}]}}),
                    json!({"type":"user/message","seq":2,"data":{"source":{"kind":"time-context"}}}),
                    json!({"type":"assistant/message","seq":3,"data":{"message":{"id":"m3","content":[{"type":"text","text":"fixture"}]}}}),
                ];
                let before = params["before_seq"].as_i64().unwrap_or(4);
                if before < 4 {
                    assert_eq!(params["through_seq"], 3);
                }
                let events: Vec<_> = all
                    .into_iter()
                    .filter(|event| event["seq"].as_i64().unwrap() < before)
                    .collect();
                json!({"events":events,"head_seq":3,"has_more":false})
            }
            "session.history" if params["session_id"] == "forward-history" => {
                assert_eq!(params["after_seq"], 1);
                assert_eq!(params["through_seq"], 5);
                assert!(params["cursor"].is_null());
                json!({"events":[event()],"head_seq":5,"next_cursor":"seq:3","has_more":true})
            }
            "session.history"
                if params["session_id"] == "reply-history" && params["cursor"].is_null() =>
            {
                json!({
                    "events":[
                        {"type":"user/message","seq":2,"data":{"source":{"kind":"runtime-context"}}},
                        {"type":"assistant/message","seq":3,"data":{"message":{
                            "id":"answer","content":[{"type":"text","text":"fixture"}]
                        }}},
                        {"type":"turn/end","seq":4}
                    ],
                    "next_cursor":"reply-cut","has_more":true,
                })
            }
            "session.history" if params["session_id"] == "reply-history" => {
                assert_eq!(params["cursor"], "reply-cut");
                json!({"events":[event()],"has_more":false})
            }
            "session.history" if params["session_id"] == "bad-history" => {
                json!({"events":[event()],"has_more":true})
            }
            "session.history" if params["session_id"] == "missing-history" => {
                send(
                    &mut writer,
                    json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32002,"message":"native target not found"}}),
                )
                .await;
                continue;
            }
            "session.history" if params["session_id"] == "reply-approval" => json!({
                "events":[{
                    "type":"user/message","seq":1,
                    "data":{"id":"m1","source":{"kind":"user","rpcId":"submitted-approval"},
                        "content":[{"type":"text","text":"fixture"}]}
                }],
                "has_more":false,
            }),
            "session.history" if params["session_id"] == "reply-question" => json!({
                "events":[{
                    "type":"user/message","seq":1,
                    "data":{"id":"m1","source":{"kind":"user","rpcId":"submitted-question"},
                        "content":[{"type":"text","text":"fixture"}]}
                }],
                "has_more":false,
            }),
            "session.history" if params["session_id"] == "reply-no-input" => json!({
                "events":[{
                    "type":"user/message","seq":1,
                    "data":{"id":"m1","source":{"kind":"user","rpcId":"submitted-none"},
                        "content":[{"type":"text","text":"fixture"}]}
                }],
                "has_more":false,
            }),
            "session.history" if params["session_id"] == "reply-native-input" => json!({
                "events":[{
                    "type":"user/message","seq":1,
                    "data":{"id":"m1","source":{"kind":"user","rpcId":"submitted-native"},
                        "content":[{"type":"text","text":"fixture"}]}
                }],
                "has_more":false,
            }),
            "session.history" if params["session_id"] == "legacy-retry-history" => {
                match params["cursor"].as_str() {
                    None => json!({
                        "events":[
                            {"type":"assistant/message","seq":10,"data":{"message":{"id":"a10","content":[{"type":"text","text":"newest"}]}}},
                            {"type":"step/end","seq":11,"data":{"turn":1,"step":1}}
                        ],
                        "head_seq":11,
                        "next_cursor":"legacy-older",
                        "has_more":true
                    }),
                    Some("legacy-older") => json!({
                        "events":[
                            {"type":"turn/start","seq":1,"data":{"turn":1}},
                            {"type":"llm/retry","seq":2,"data":{"retryId":"r1","turn":1,"step":1}},
                            {"type":"llm/retry","seq":3,"data":{"retryId":"r2","turn":1,"step":1}}
                        ],
                        "head_seq":11,
                        "has_more":false
                    }),
                    _ => json!({"events":[],"has_more":false}),
                }
            }
            "session.history" if params["session_id"] == "oversized-turn-history" => {
                // One assistant turn spans 1200 raw events (seq 7..=1206), far
                // more than one read batch. Pages are served newest-first and
                // the continuation is either an opaque native cursor or the
                // projected window's `before_seq`.
                const TOTAL: i64 = 1_255;
                let limit = params["limit"].as_i64().unwrap_or(50).clamp(1, 400);
                let end = params["before_seq"]
                    .as_i64()
                    .or_else(|| {
                        params["cursor"]
                            .as_str()
                            .and_then(|cursor| cursor.strip_prefix("big-"))
                            .and_then(|value| value.parse::<i64>().ok())
                    })
                    .unwrap_or(TOTAL + 1)
                    .min(TOTAL + 1);
                let start = (end - limit).max(1);
                let events: Vec<Value> = (start..end).map(oversized_turn_history_event).collect();
                let next = (start > 1).then(|| format!("big-{start}"));
                json!({
                    "events": events,
                    "head_seq": TOTAL,
                    "next_cursor": next,
                    "has_more": start > 1
                })
            }
            "session.history" if params["session_id"] == "pages" && params["cursor"].is_null() => {
                assert_eq!(params["limit"], 1);
                json!({"events":[event()],"has_more":true,"next_cursor":"opaque-fixture"})
            }
            "session.history" if params["session_id"] == "pages" => {
                assert_eq!(params["cursor"], "opaque-fixture");
                json!({"events":[],"has_more":false})
            }
            "session.history" => json!({"events":[event()],"has_more":false}),
            "session.watch" => json!({"watch_id":"watch","baseline_seq":1,"live_epoch":"epoch"}),
            "session.unwatch" | "approval.unsubscribe" => json!({"ok":true}),
            "session.create"
                if params["preferred_session_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("create-error-")) =>
            {
                let code = match params["preferred_session_id"].as_str().unwrap() {
                    "create-error-conflict" | "create-error-agent-busy" => -32005,
                    "create-error-preset" => -32017,
                    "create-error-workspace" => -32016,
                    "create-error-invalid" => -32602,
                    "create-error-incarnation" => -32010,
                    "create-error-unavailable" => -32012,
                    _ => unreachable!("unexpected create-error fixture"),
                };
                send(
                    &mut writer,
                    json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":code,"message":"fixture rejection"}}),
                )
                .await;
                continue;
            }
            "session.create" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["cwd"], "/fixture");
                assert_eq!(params["preferred_session_id"], "native-preferred");
                json!({"session_id":"created","disposition":"created"})
            }
            "session.send" if params["request_id"] == "disconnect" => break,
            "session.send" if params["request_id"] == "start-idle" => {
                assert_eq!(params["session_id"], "cold-queue");
                assert!(params["mode"].is_null());
                json!({"outcome":"accepted"})
            }
            "session.send" if params["request_id"] == "steer-without-turn" => {
                assert_eq!(params["mode"], "steer");
                assert!(params["expected_turn"].is_null());
                json!({"outcome":"accepted"})
            }
            "session.send" if params["request_id"] == "with-image" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(
                    params["attachments"],
                    json!([
                        {"type":"image","mediaType":"image/png","name":"fixture.png","data":"YWJj"}
                    ])
                );
                json!({"outcome":"accepted"})
            }
            "session.send" | "session.cancel" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["expected_turn"], "2");
                json!({"outcome":"accepted"})
            }
            "session.fork" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["at_seq"], 2);
                json!({"session_id":"forked","parent_session_id":"session"})
            }
            "session.wait" if params.get("wait_id").is_some() => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                pending_waits.insert(params["wait_id"].as_str().unwrap().to_string());
                let idle = params["session_id"] == "wait-idle";
                let reason = if idle {
                    "idle"
                } else if params["session_id"] == "wait-invalid" {
                    "invalid"
                } else {
                    "timeout"
                };
                json!({"reason":reason,"state":{"active":true,"running":!idle,"queue":[]},"output":{"ignored":"fixture"}})
            }
            "session.wait" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                json!({"state":{"running":false}})
            }
            "question.cancel" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                json!({"outcome":"cancelled"})
            }
            "session.cancel_wait" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                let wait_id = params.get("wait_id").and_then(Value::as_str).unwrap_or("");
                if !wait_id.is_empty() && pending_waits.remove(wait_id) {
                    json!({"outcome":"cancelled"})
                } else {
                    // Matches the plugin: waits are keyed by session and wait ID
                    // and unknown or already-settled waits are not pending.
                    json!({"outcome":"not_pending"})
                }
            }
            "model.list" => json!({
                "groups":[{"id":"fixture","models":[{"id":"model","reasoning":{"efforts":[{"id":"low"}],"defaultEffort":"low"}}]}],
            }),
            "model.read" if params["session_id"] == "no-next-model" => json!({
                "next":null,"last_used":{"provider":"fixture","model":"last-used","effort":"low"},
                "default_selection":{"provider":"fixture","model":"default","effort":"low"},
            }),
            "model.read" => json!({"next":{"provider":"fixture","model":"model","effort":"low"}}),
            "model.select" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["effort"], "low");
                json!({
                    "selected":{"provider":"fixture","model":"model","effort":"low"},
                    "effect_scope":"session_and_source_default_attempt",
                    "default_persistence":"unconfirmed",
                })
            }
            "queue.read" if params["session_id"] == "queue-race" => {
                let mut response = queue();
                response["version"] = json!(queue_revision.to_string());
                response
            }
            "queue.update" if params["session_id"] == "queue-race" => {
                let requested = params["expected_version"]
                    .as_str()
                    .and_then(|version| version.parse::<u64>().ok());
                if requested != Some(queue_revision) {
                    send(&mut writer, json!({
                        "jsonrpc":"2.0","id":request["id"],"error":{"code":-32005,"message":"queue_version_changed"},
                    })).await;
                    continue;
                }
                queue_revision += 1;
                json!({"outcome":"accepted"})
            }
            "queue.read" => {
                assert_ne!(params["session_id"], "cold-queue");
                queue()
            }
            "queue.update" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["expected_version"], "queue-version");
                assert_eq!(params["item_id"], "queue:one");
                assert!(matches!(
                    params["op"].as_str(),
                    Some("edit" | "remove" | "promote")
                ));
                json!({"outcome":"accepted","items":[],"version":"after"})
            }
            "approval.list" if params["session_id"] == "wait-approval" => {
                let mut item = approval();
                item["session_id"] = json!("wait-approval");
                json!({"items":[item]})
            }
            "approval.list"
                if params["session_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("wait-")) =>
            {
                json!({"items":[]})
            }
            "approval.list" if params["session_id"] == "reply-approval" => {
                let mut item = approval();
                item["session_id"] = json!("reply-approval");
                json!({"items":[item]})
            }
            "approval.list"
                if params["session_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("reply-")) =>
            {
                json!({"items":[]})
            }
            "approval.list" => json!({"items":[approval()]}),
            "approval.subscribe" => json!({"subscription_id":"approvals","pending":[approval()]}),
            "approval.decide" if params["guard"] != "guard-v1" => {
                send(&mut writer, json!({
                    "jsonrpc":"2.0","id":request["id"],"error":{"code":-32005,"message":"guard_mismatch"},
                })).await;
                continue;
            }
            "approval.decide" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["version"], 1);
                assert_eq!(params["decision"], "approve");
                json!({"outcome":"confirmed","winner":"remote","decision":"approve"})
            }
            "question.list" if params["session_id"] == "unavailable" => {
                json!({"availability":"unavailable","items":[]})
            }
            "question.list" if params["session_id"] == "unsupported" => {
                json!({"availability":"unsupported","items":[]})
            }
            "question.content" => {
                let detail = br#"[{"id":"q1","question":"fixture"}]"#;
                assert_eq!(params["session_id"], "deferred-questions");
                assert_eq!(params["question_id"], "native-batch");
                let offset = params["offset"].as_u64().unwrap() as usize;
                let data = &detail[offset..detail.len().min(offset + 9)];
                let (offset, data) = match params["guard"].as_str().unwrap() {
                    "wrong-offset" => (offset + 1, STANDARD.encode(data)),
                    "bad-base64" => (offset, "!".into()),
                    "empty-chunk" => (offset, String::new()),
                    "guard" => (offset, STANDARD.encode(data)),
                    _ => panic!("unexpected question guard"),
                };
                json!({"offset": offset, "data_base64": data, "serialized_bytes": detail.len()})
            }
            "question.list" if params["session_id"] == "deferred-questions" => {
                assert_eq!(params["defer_content"], true);
                json!({
                    "availability":"available","stamp":{"observation_epoch":"inventory","revision":3},
                    "items":[{
                        "question_id":"native-batch","session_id":"deferred-questions",
                        "source_epoch":"broker","guard":"guard","version":1,
                        "answerable":true,"state":"continued",
                        "content": {
                            "serialized_bytes": br#"[{"id":"q1","question":"fixture"}]"#.len(),
                            "minimum_wire_bytes": 7,
                        }
                    }]
                })
            }
            "question.list" if params["session_id"] == "inconsistent-question-summary" => {
                json!({
                    "availability":"available","stamp":{"observation_epoch":"inventory","revision":3},
                    "items":[{
                        "question_id":"native-batch","session_id":"inconsistent-question-summary",
                        "source_epoch":"broker","guard":"guard","version":1,
                        "answerable":true,"state":"continued",
                        "content": {"serialized_bytes": 10, "minimum_wire_bytes": 11}
                    }]
                })
            }
            "question.list" if params["session_id"] == "batch-questions" => {
                assert_eq!(params["normalize_admission"], true);
                assert_eq!(params["defer_content"], true);
                json!({
                    "availability":"available","stamp":{"observation_epoch":"inventory","revision":3},
                    "items":[{
                        "question_id":"native-batch","session_id":"batch-questions",
                        "source_epoch":"broker","guard":"guard","version":1,
                        "answerable":true,"state":"continued",
                        "questions":[{"id":"q1","question":"First"},
                                     {"id":"q2","question":"Second","multiSelect":true}]
                    }]
                })
            }
            "question.list" if params["session_id"] == "wait-question" => {
                json!({"availability":"available","items":[{
                    "question_id":"test-open","session_id":"wait-question","guard":"fixture-guard","version":1,
                    "state":"open","questions":[{"id":"q","question":"Fixture"}],
                }]})
            }
            "question.list" if params["session_id"] == "reply-question" => {
                json!({"availability":"available","items":[{
                    "question_id":"reply-question-batch","session_id":"reply-question",
                    "guard":"fixture-guard","version":1,"state":"open",
                    "questions":[{"id":"q","question":"Fixture"}],
                }]})
            }
            "question.list"
                if params["session_id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("reply-")) =>
            {
                json!({"availability":"available","items":[]})
            }
            "question.list" => json!({"availability":"available","items":[{
                "question_id":"batch","session_id":"session","guard":"question-guard","version":1,
                "questions":[{"id":"q","question":"Fixture","options":[{"label":"Yes"}]},{"id":"q2","question":"Optional"}]
            }]}),
            "question.abort_answer" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["answer_id"].as_str().unwrap().len(), 32);
                json!({"outcome":"not_pending"})
            }
            "question.answer" if params["question_id"] == "native-batch" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["admission_receipt"], true);
                assert_eq!(params["preserve_native_selection"], true);
                assert_eq!(params["guard"], "guard");
                assert_eq!(
                    params["answer"],
                    json!({"answers": [
                        {"id":"q2","selected":["B","A"]}, {"id":"q1","selected":[],"custom":"fixture"}
                    ]})
                );
                json!({"outcome":"reply_queued"})
            }
            "question.answer" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["question_id"], "batch");
                assert_eq!(params["guard"], "question-guard");
                let answer = &params["answer"];
                if answer["answers"][0].get("custom").is_some() {
                    assert_eq!(
                        answer,
                        &json!({"answers":[{"id":"q","selected":[],"custom":"fixture"},{"id":"q2","selected":[]}]})
                    );
                    json!({"outcome":"unknown"})
                } else {
                    assert_eq!(
                        answer,
                        &json!({"answers":[{"id":"q","selected":["Yes"]},{"id":"q2","selected":[]}]})
                    );
                    json!({"outcome":"confirmed"})
                }
            }
            "attachment.open" => {
                assert_eq!(params["session_id"], "session");
                assert_eq!(params["attachment_ref"]["width"], 1);
                json!({
                    "handle":params["attachment_ref"]["name"],"media_type":"application/octet-stream","name":"fixture","size":5,
                    "max_chunk_bytes":3,"expires_at_unix_ms":
                        if params["attachment_ref"]["name"] == "expired" { 1 } else { 9_999_999_999_999i64 },
                })
            }
            "attachment.pull" if params["handle"] == "non-base64" => {
                json!({"offset":0,"length":3,"data_base64":"bad!","final":false})
            }
            "attachment.pull" if params["handle"] == "wrong-length" => {
                json!({"offset":0,"length":1,"data_base64":"YWJj","final":false})
            }
            "attachment.pull" if params["handle"] == "invalid-digest" => {
                json!({"offset":2,"length":3,"data_base64":"YWJj","final":true,"total_size":5,"sha256_hex":"invalid"})
            }
            "attachment.pull" if params["offset"] == 0 => {
                assert_eq!(params["max_bytes"], 3);
                json!({"offset":0,"length":3,"data_base64":"YWJj","final":false})
            }
            "attachment.pull" => json!({
                "offset":3,"length":2,"data_base64":"ZGU=","final":true,"total_size":5,
                "sha256_hex":"36bbe50ed96841d10443bcb670d6554f0a34b761be67ec9c4a8ad2c0c44ca42c",
            }),
            "attachment.close" => json!({"ok":true}),
            method => panic!("unexpected fixture method {method}"),
        };
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":request["id"],"result":response}),
        )
        .await;
        if method == "session.watch" {
            let session_id = params["session_id"].as_str().unwrap_or_default();
            match session_id {
                "failed-turn" => {
                    send_turn_outcome_fixture(&mut writer, "watch", session_id, "failed").await
                }
                "interrupted-turn" => {
                    send_turn_outcome_fixture(&mut writer, "watch", session_id, "interrupted").await
                }
                "completed-turn" => {
                    send_turn_outcome_fixture(&mut writer, "watch", session_id, "completed").await
                }
                _ => {
                    send(&mut writer, json!({
                        "jsonrpc":"2.0","method":"session.event",
                        "params":{"watch_id":"watch","session_id":"session","seq":1,"event":{"type":"event","event":event()}}
                    })).await;
                    send(&mut writer, json!({
                        "jsonrpc":"2.0","method":"session.gap",
                        "params":{"watch_id":"watch","session_id":"session","latest_seq":1,"reason":"overflow"}
                    })).await;
                }
            }
        } else if method == "approval.subscribe" {
            send(
                &mut writer,
                json!({
                    "jsonrpc":"2.0","method":"approval.changed",
                    "params":{"subscription_id":"approvals","kind":"resolved","approval":approval()}
                }),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn socket_rpc_round_trip_and_mutation_fences() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].live);
    assert_eq!(rows[0].agent_key, PROFILE_ID);
    assert_eq!(rows[0].locator.as_deref(), home.profile.to_str());
    let instance = adapter.attach(&rows[0]).await.unwrap();
    let connection = instance.connection;
    let session = NativeSessionId("session".into());
    let first = connection.list_sessions(None).await.unwrap();
    assert_eq!(first.sessions[0].title, "Fixture");
    assert!(
        first.sessions[0].needs_confirmation,
        "the adapter must carry native pending confirmation into the inventory"
    );
    assert_eq!(first.completeness, Completeness::Partial);
    assert_eq!(
        connection
            .list_sessions(first.next_cursor)
            .await
            .unwrap()
            .completeness,
        Completeness::Complete
    );
    assert_eq!(
        connection
            .read_history(&session, None, 100)
            .await
            .unwrap()
            .messages[0]
            .message_id,
        "original"
    );
    let state = connection.read_state(&session).await.unwrap();
    assert_eq!(state.selected_model.as_deref(), Some("fixture/model"));
    assert_eq!(state.turn, Some(NativeTurnId("2".into())));
    let catalog = connection.models(&session).await.unwrap();
    assert_eq!(catalog.groups[0].id, "fixture");
    assert_eq!(catalog.groups[0].models[0].id, "model");
    assert_eq!(catalog.groups[0].models[0].efforts, ["low"]);
    assert_eq!(
        connection.queue(&session).await.unwrap().entries[0].text,
        "fixture"
    );
    let cold = connection
        .queue(&NativeSessionId("cold-queue".into()))
        .await
        .unwrap();
    assert!(!cold.available && !cold.running);
    assert!(cold.entries.is_empty());
    let created = connection
        .create_session(CreateRequest {
            request_id: "create".into(),
            preferred_session: Some(NativeSessionId("native-preferred".into())),
            cwd: Some("/fixture".into()),
            workspace: None,
            preset: None,
        })
        .await
        .unwrap();
    assert_eq!(created.native_id.0, "created");

    assert_eq!(
        connection
            .execute(NativeCommand::Fork {
                session: session.clone(),
                from_turn: Some(NativeTurnId("2".into())),
            })
            .await
            .unwrap(),
        whalerein_hub::ExecutionOutcome::Confirmed(whalerein_hub::Receipt::new("forked")),
    );

    let model = connection
        .execute(NativeCommand::SetModel {
            session: session.clone(),
            model: "fixture/model".into(),
            effort: Some("low".into()),
        })
        .await
        .unwrap();
    let whalerein_hub::ExecutionOutcome::Confirmed(receipt) = model else {
        panic!("expected model selection to be confirmed");
    };
    let selection = receipt.model_selection.unwrap();
    assert_eq!(selection.provider, "fixture");
    assert_eq!(selection.model, "model");
    assert_eq!(selection.effort.as_deref(), Some("low"));
    assert_eq!(selection.effect_scope, "session_and_source_default_attempt");
    assert_eq!(selection.default_persistence, "unconfirmed");

    let commands = [
        NativeCommand::Send {
            request_id: "send".into(),
            session: session.clone(),
            input: TurnInput::Steer {
                turn: NativeTurnId("2".into()),
                text: "fixture".into(),
            },
        },
        NativeCommand::Interrupt {
            session: session.clone(),
            turn: Some(NativeTurnId("2".into())),
        },
        NativeCommand::QueueEdit {
            session: session.clone(),
            item: "queue:one".into(),
            text: "new fixture".into(),
        },
        NativeCommand::QueueRemove {
            session: session.clone(),
            item: "queue:one".into(),
        },
        NativeCommand::QueuePromote {
            session: session.clone(),
            item: "queue:one".into(),
        },
    ];
    for command in commands {
        assert!(connection.execute(command).await.unwrap().is_confirmed());
    }

    let mut permission = connection
        .approvals(Some(&session))
        .await
        .unwrap()
        .remove(0);
    assert!(connection
        .resolve_approval(&permission, Decision::Approve)
        .await
        .unwrap()
        .is_confirmed());
    permission.native_guard = "stale".into();
    assert!(matches!(
        connection
            .resolve_approval(&permission, Decision::Approve)
            .await
            .unwrap(),
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
    let question = connection
        .questions(Some(&session))
        .await
        .unwrap()
        .remove(0);
    assert!(connection
        .answer_question(
            &question,
            QuestionAnswer {
                selected: vec!["Yes".into()],
                free_text: None
            }
        )
        .await
        .unwrap()
        .is_confirmed());

    let reference = NativeAttachmentRef {
        attachment_id: "sha256:fixture".into(),
        media_type: "application/octet-stream".into(),
        width: Some(1),
        height: Some(1),
        bytes: Some(5),
        name: Some("fixture".into()),
    };
    let attachment = connection
        .open_attachment(&session, &reference)
        .await
        .unwrap();
    let chunk = connection
        .pull_attachment(&attachment.native_handle, 0, 100)
        .await
        .unwrap();
    assert_eq!(chunk.data, b"abc");
    assert_eq!(chunk.total_size, 5);
    let final_chunk = connection
        .pull_attachment(&attachment.native_handle, 3, 100)
        .await
        .unwrap();
    assert!(final_chunk.final_chunk);
    assert_eq!(final_chunk.data, b"de");
    assert_eq!(final_chunk.sha256.unwrap().len(), 32);
    connection
        .close_attachment(&attachment.native_handle, false)
        .await
        .unwrap();

    let mut watch = connection
        .watch(
            &session,
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .unwrap();
    let mut history = false;
    let mut gap = false;
    let mut requested = false;
    let mut resolved = false;
    for _ in 0..4 {
        let event = tokio::time::timeout(Duration::from_secs(1), watch.events.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            SourceEvent::HistoryBatch { .. } => history = true,
            SourceEvent::Gap { .. } => gap = true,
            SourceEvent::ApprovalRequested(_) => requested = true,
            SourceEvent::ApprovalResolved { .. } => resolved = true,
            _ => panic!("unexpected event"),
        }
    }
    assert!(history && gap && requested && resolved);

    let lost = connection
        .execute(NativeCommand::Send {
            request_id: "disconnect".into(),
            session,
            input: TurnInput::Text("fixture".into()),
        })
        .await
        .unwrap();
    assert!(lost.is_unknown());
    assert!(!connection.probe_live().await);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), watch.events.recv())
            .await
            .unwrap()
            .is_none()
    );
    server.abort();
}

/// Turn outcomes observed through the real adapter watch must come from the
/// durable `turn/end` reason: a failed attempt settlement must not become a
/// committed turn, an interrupted partial message must not become a completed
/// turn, and a completed message keeps its attempt association.
#[tokio::test]
async fn watch_turn_outcomes_are_authoritative_at_turn_end() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    for (name, expected_committed, expected_origin) in [
        ("failed-turn", false, None),
        ("interrupted-turn", false, Some(None)),
        ("completed-turn", true, Some(Some("attempt-1"))),
    ] {
        let session = NativeSessionId(name.into());
        let mut watch = connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: false,
                },
            )
            .await
            .unwrap();
        let mut events = Vec::new();
        let ended = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = watch
                    .events
                    .recv()
                    .await
                    .unwrap_or_else(|| panic!("watch for {name} closed early"));
                events.push(event);
                if matches!(
                    events.last(),
                    Some(SourceEvent::RunPhaseChanged { running: false, .. })
                ) {
                    break;
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "watch for {name} did not reach its turn end");
        let outcomes: Vec<bool> = events
            .iter()
            .filter_map(|event| match event {
                SourceEvent::Live {
                    update: whalerein_hub::LiveUpdate::Ended { committed, .. },
                    ..
                } => Some(*committed),
                _ => None,
            })
            .collect();
        assert_eq!(
            outcomes.last(),
            Some(&expected_committed),
            "{name}: the turn outcome must match turn/end: {events:?}"
        );
        assert!(
            events.windows(2).any(|pair| matches!(
                pair,
                [
                    SourceEvent::Live {
                        update: whalerein_hub::LiveUpdate::Ended { committed, .. },
                        ..
                    },
                    SourceEvent::RunPhaseChanged { running: false, .. },
                ] if *committed == expected_committed
            )),
            "{name}: the turn outcome must immediately precede the run phase end: {events:?}"
        );
        let origin = events.iter().find_map(|event| match event {
            SourceEvent::HistoryBatch { messages, .. } => messages
                .iter()
                .find(|message| message.role == "assistant")
                .map(|message| message.origin_attempt.clone()),
            _ => None,
        });
        assert_eq!(
            origin,
            expected_origin.map(|origin| origin.map(str::to_owned)),
            "{name}: unexpected committed assistant attempt association: {events:?}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn create_refusals_map_to_definite_adapter_errors() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let request = |id: &str| CreateRequest {
        request_id: format!("create-{id}"),
        preferred_session: Some(NativeSessionId(id.into())),
        cwd: None,
        workspace: None,
        preset: None,
    };
    for id in ["create-error-conflict", "create-error-agent-busy"] {
        assert!(
            matches!(
                connection.create_session(request(id)).await,
                Err(AdapterError::Rejected(RejectCode::Conflict))
            ),
            "{id} must be a definite conflict"
        );
    }
    assert!(matches!(
        connection
            .create_session(request("create-error-preset"))
            .await,
        Err(AdapterError::CreatePresetNotFound)
    ));
    assert!(matches!(
        connection
            .create_session(request("create-error-workspace"))
            .await,
        Err(AdapterError::CreateWorkspaceNotFound)
    ));
    assert!(matches!(
        connection
            .create_session(request("create-error-invalid"))
            .await,
        Err(AdapterError::Rejected(RejectCode::InvalidRequest))
    ));
    assert!(matches!(
        connection
            .create_session(request("create-error-incarnation"))
            .await,
        Err(AdapterError::Rejected(RejectCode::StaleTarget))
    ));
    // A nested placement/setup failure may follow a write and stays uncertain.
    assert!(matches!(
        connection
            .create_session(request("create-error-unavailable"))
            .await,
        Err(AdapterError::Protocol(_))
    ));
    server.abort();
}

#[tokio::test]
async fn discovery_ignores_stale_endpoints_and_reports_two_incarnations() {
    let home = TestHome::new();
    home.package_installed();
    let initial = home.serve(INCARNATION);
    let stale = "44444444444444444444444444444444";
    drop(home.listen(stale));
    let stale_path = home.endpoint_path(stale);
    let adapter = home.adapter();
    assert_eq!(adapter.discover().await.unwrap().len(), 1);
    let second = home.serve(SECOND);
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].instance_id, rows[1].instance_id);
    assert_eq!(rows[0].agent_key, rows[1].agent_key);
    let health = adapter
        .app_server_healths(&[&rows[0], &rows[1]])
        .await
        .unwrap();
    for item in health {
        let item = item.unwrap();
        assert_eq!(item.state, AppServerState::Conflict);
        assert!(!item.repairable);
    }
    assert!(stale_path.exists());
    initial.abort();
    second.abort();
    assert!(initial.await.unwrap_err().is_cancelled());
    assert!(second.await.unwrap_err().is_cancelled());

    assert!(home.endpoint_path(INCARNATION).exists());
    let stopped = adapter
        .app_server_healths(&[&rows[0], &rows[1]])
        .await
        .unwrap();
    assert!(stopped
        .iter()
        .all(|item| item.as_ref().is_some_and(|health| {
            health.running_version.is_none() && health.state == AppServerState::Restart
        })));
}

#[tokio::test]
async fn discovery_fails_closed_on_previous_plugin() {
    let home = TestHome::new();
    let adapter = home.adapter();
    home.previous_installed();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(
        rows[0].install,
        whalerein_hub::InstallState::InstalledWithoutPlugin
    );
    let server = home.serve(INCARNATION);
    home.package_installed();
    let rows = adapter.discover().await.unwrap();
    assert!(adapter.attach(&rows[0]).await.is_err());
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Conflict);
    assert!(health.repairable);
    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn discovery_fails_closed_on_untrusted_unix_paths() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    permissions(&home.run, 0o755);
    assert!(instances(Some(&home.run)).await.is_err());
    permissions(&home.run, 0o700);
    let link = home.home.join("run-link");
    std::os::unix::fs::symlink(&home.run, &link).unwrap();
    assert!(instances(Some(&link)).await.is_err());
    permissions(&home.endpoint_path(INCARNATION), 0o660);
    assert!(instances(Some(&home.run)).await.unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn rejects_incompatible_handshake_and_oversize_response() {
    let home = TestHome::new();
    let mut listener = home.listen(INCARNATION);
    let server = tokio::spawn(async move {
        let socket = listener.accept().await.unwrap();
        let (reader, mut writer) = tokio::io::split(socket);
        let _ = BufReader::new(reader).lines().next_line().await.unwrap();
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32011,"message":"protocol_mismatch"}}),
        )
        .await;

        let socket = listener.accept().await.unwrap();
        let (reader, mut writer) = tokio::io::split(socket);
        let _ = BufReader::new(reader).lines().next_line().await.unwrap();
        let _ = writer.write_all(&vec![b' '; MAX_FRAME_BYTES + 2]).await;
    });
    let endpoint = home.endpoint(INCARNATION);
    assert!(connect(&home.run, &endpoint).await.is_err());
    assert!(connect(&home.run, &endpoint).await.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn apply_dual_plugin_repair_requires_a_new_incarnation() {
    let home = TestHome::new();
    home.package_installed();
    let old = home.serve(INCARNATION);
    let runner = home.dsh_script(
        r#"#!/bin/sh
set -eu
test "$1" = plugin
test "$2" = --profile
test "$3" = work
test "$4" = remove
rmdir "$DSH_HOME/profiles/$3/node_modules/$5"
"#,
        r#"@echo off
setlocal
if not "%~1"=="plugin" exit /b 2
if not "%~2"=="--profile" exit /b 2
if not "%~3"=="work" exit /b 2
if not "%~4"=="remove" exit /b 2
rmdir "%DSH_HOME%\profiles\%~3\node_modules\%~5"
exit /b %errorlevel%
"#,
    );
    let config = home.config().with_dsh_bin(runner.to_str().unwrap());
    let adapter = DshAdapter::with_runtime(config.clone(), Some(home.run.clone())).unwrap();
    let initial = adapter.discover().await.unwrap().remove(0);
    let attached = adapter.attach(&initial).await.unwrap();
    assert_eq!(
        adapter.app_server_health(&initial).await.unwrap().state,
        AppServerState::Ready
    );
    home.previous_installed();
    assert!(!attached.connection.probe_live().await);
    let conflict = adapter.discover().await.unwrap().remove(0);
    assert_eq!(
        adapter.app_server_health(&conflict).await.unwrap().state,
        AppServerState::Conflict
    );
    assert!(adapter.apply_bundled_app_server(&conflict).await.unwrap());

    let reloaded = DshAdapter::with_runtime(config, Some(home.run.clone())).unwrap();
    let stale = reloaded.discover().await.unwrap().remove(0);
    assert_eq!(
        reloaded.app_server_health(&stale).await.unwrap().state,
        AppServerState::Restart
    );
    assert!(reloaded.attach(&stale).await.is_err());
    old.abort();
    old.await.unwrap_err();
    let new = home.serve(SECOND);
    let clean = reloaded.discover().await.unwrap().remove(0);
    assert_eq!(clean.agent_key, stale.agent_key);
    assert_ne!(clean.instance_id, stale.instance_id);
    assert_eq!(
        reloaded.app_server_health(&clean).await.unwrap().state,
        AppServerState::Ready
    );
    assert!(reloaded.attach(&clean).await.is_ok());
    new.abort();
}

#[tokio::test]
async fn passive_wait_and_explicit_cancel_are_on_the_same_rpc_session() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let attached = adapter.attach(&row).await.unwrap();
    let native = connect(&home.run, &row.endpoint.descriptor).await.unwrap();
    let connection = DshConnection::new(attached.identity, attached.capabilities, native);
    let session = NativeSessionId("session".into());
    let waited = connection.wait(&session, Some(50), Some(1)).await.unwrap();
    assert_eq!(waited["state"]["running"], false);
    assert_eq!(
        connection.wait_state(&session).await.unwrap()["state"]["running"],
        true
    );
    assert_eq!(
        connection.cancel_wait(&session).await.unwrap()["outcome"],
        "not_pending"
    );
    assert_eq!(
        connection
            .cancel_question("batch", "question-guard")
            .await
            .unwrap()["outcome"],
        "cancelled"
    );
    server.abort();
}

#[tokio::test]
async fn wait_ids_cancel_only_a_pending_wait() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let native = connect(&home.run, &home.endpoint(INCARNATION))
        .await
        .unwrap();
    let incarnation = native.hello.incarnation_id.clone();
    let cancel = |wait_id: &str| {
        let rpc = std::sync::Arc::clone(&native.rpc);
        let incarnation = incarnation.clone();
        let wait_id = wait_id.to_string();
        async move {
            rpc.request(
                "session.cancel_wait",
                json!({
                    "session_id": "session",
                    "wait_id": wait_id,
                    "expected_incarnation_id": incarnation,
                }),
            )
            .await
            .unwrap()
        }
    };
    assert_eq!(cancel("absent").await["outcome"], "not_pending");
    let waited = native
        .rpc
        .request(
            "session.wait",
            json!({
                "session_id": "wait-running",
                "wait_id": "pending-wait",
                "timeout_ms": 1,
                "expected_incarnation_id": incarnation,
            }),
        )
        .await
        .unwrap();
    assert_eq!(waited["reason"], "timeout");
    assert_eq!(cancel("pending-wait").await["outcome"], "cancelled");
    // A wait is settled once; a repeated cancellation is not pending.
    assert_eq!(cancel("pending-wait").await["outcome"], "not_pending");
    server.abort();
}

#[tokio::test]
async fn recovered_reply_uses_a_fixed_history_continuation() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let reply = connection
        .read_message_reply(&NativeSessionId("reply-history".into()), "original")
        .await
        .unwrap();
    assert!(
        matches!(reply, MessageReplyEvidence::Committed { message_id, .. } if message_id == "answer")
    );
    for (session, expected) in [
        ("session", MessageReplyEvidence::Pending),
        ("cold-queue", MessageReplyEvidence::Uncertain),
    ] {
        assert_eq!(
            connection
                .read_message_reply(&NativeSessionId(session.into()), "missing")
                .await
                .unwrap(),
            expected,
        );
    }
    assert!(matches!(
        connection
            .read_message_reply(&NativeSessionId("bad-history".into()), "original")
            .await,
        Err(AdapterError::Protocol(_))
    ));
    server.abort();
}

#[tokio::test]
async fn pending_approval_on_the_submitted_turn_reports_input_required() {
    use whalerein_hub::{MessageInputKind, MessageReplyEvidence};
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    assert_eq!(
        connection
            .read_message_reply(
                &NativeSessionId("reply-approval".into()),
                "submitted-approval"
            )
            .await
            .unwrap(),
        MessageReplyEvidence::InputRequired {
            kinds: vec![MessageInputKind::Approval],
        },
    );
    server.abort();
}

#[tokio::test]
async fn pending_question_on_the_submitted_turn_reports_input_required() {
    use whalerein_hub::{MessageInputKind, MessageReplyEvidence};
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    assert_eq!(
        connection
            .read_message_reply(
                &NativeSessionId("reply-question".into()),
                "submitted-question"
            )
            .await
            .unwrap(),
        MessageReplyEvidence::InputRequired {
            kinds: vec![MessageInputKind::Question],
        },
    );
    server.abort();
}

#[tokio::test]
async fn native_wait_state_pending_input_on_the_submitted_turn_reports_input_required() {
    use whalerein_hub::{MessageInputKind, MessageReplyEvidence};
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    assert_eq!(
        connection
            .read_message_reply(
                &NativeSessionId("reply-native-input".into()),
                "submitted-native"
            )
            .await
            .unwrap(),
        MessageReplyEvidence::InputRequired {
            kinds: vec![MessageInputKind::Question],
        },
    );
    server.abort();
}

#[tokio::test]
async fn a_running_submitted_turn_without_pending_input_stays_pending() {
    use whalerein_hub::MessageReplyEvidence;
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    assert_eq!(
        connection
            .read_message_reply(&NativeSessionId("reply-no-input".into()), "submitted-none")
            .await
            .unwrap(),
        MessageReplyEvidence::Pending,
    );
    server.abort();
}

#[tokio::test]
async fn an_unseen_submission_does_not_inherit_another_operations_pending_approval() {
    use whalerein_hub::MessageReplyEvidence;
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    // The fixture has a pending approval owned by the "session" operation
    // while this submission is absent from the transcript.
    assert_eq!(
        connection
            .read_message_reply(&NativeSessionId("session".into()), "missing")
            .await
            .unwrap(),
        MessageReplyEvidence::Pending,
    );
    server.abort();
}

#[tokio::test]
async fn projected_history_resumes_before_the_first_retained_row() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("projected-history".into());
    let first = connection.read_history(&session, None, 2).await.unwrap();
    assert!(!first.complete);
    assert_eq!(
        first
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["context-2", "m3"]
    );
    let cursor = first.next_cursor.unwrap();
    assert!(matches!(
        connection
            .read_history_at(
                &session,
                Some(cursor.clone()),
                Some(HistoryCursor("seq:4".into())),
                2
            )
            .await,
        Err(AdapterError::Protocol(_))
    ));
    let second = connection
        .read_history(&session, Some(cursor), 2)
        .await
        .unwrap();
    assert!(second.complete && second.next_cursor.is_none());
    assert_eq!(second.head_cursor, Some(HistoryCursor("seq:3".into())));
    assert_eq!(second.messages[0].message_id, "m1");
    server.abort();
}

/// An accepted limit above the raw-batch bound must stay a bounded request, not
/// panic the Host when the projection widens the native batch.
#[tokio::test]
async fn a_large_history_limit_never_panics_the_projected_read() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("projected-history".into());
    for limit in [201, 500] {
        let page = connection
            .read_history(&session, None, limit)
            .await
            .unwrap_or_else(|error| panic!("limit {limit} must remain readable: {error:?}"));
        assert!(page.complete);
        assert_eq!(
            page.messages
                .iter()
                .map(|message| message.message_id.as_str())
                .collect::<Vec<_>>(),
            ["m1", "context-2", "m3"]
        );
    }
    server.abort();
}

#[tokio::test]
async fn an_oversized_turn_is_never_split_across_history_pages() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("oversized-turn-history".into());

    // Each page holds ten projected messages; the oversized turn can only be
    // delivered on the page that can reach its `turn/start` event.
    let mut cursor = None;
    let mut chunk_replies: Vec<(String, String)> = Vec::new();
    let mut pages = 0usize;
    loop {
        pages += 1;
        assert!(pages < 32, "history pagination must terminate");
        let page = connection.read_history(&session, cursor, 10).await.unwrap();
        for message in &page.messages {
            if message.role == "assistant" && message.text.contains("chunk ") {
                chunk_replies.push((message.message_id.clone(), message.text.clone()));
            }
        }
        if page.complete {
            assert!(page.next_cursor.is_none());
            break;
        }
        cursor = page.next_cursor;
        assert!(cursor.is_some(), "an incomplete page needs a continuation");
    }

    assert_eq!(
        chunk_replies.len(),
        1,
        "the oversized turn must be delivered exactly once, got {chunk_replies:?}"
    );
    let (id, text) = &chunk_replies[0];
    assert_eq!(id, "a1206", "the complete turn keeps its native message id");
    assert!(
        text.contains("chunk 7") && text.contains("chunk 1206"),
        "a page may not expose a partial oldest turn, got {text:?}"
    );
    server.abort();
}

#[tokio::test]
async fn an_unreachable_turn_boundary_fails_explicitly_instead_of_returning_a_partial_turn() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("oversized-turn-history".into());

    // A two-message page asks for an eight-event raw batch. Reaching the
    // oversized turn's start would take far more batches than the bounded raw
    // read allows, so the read must fail explicitly (payload_too_large) rather
    // than return a partial turn that the older page would re-project.
    let mut cursor = None;
    let outcome = loop {
        let page = match connection.read_history(&session, cursor, 2).await {
            Ok(page) => page,
            Err(error) => break Err(error),
        };
        if page.complete {
            break Ok(page);
        }
        cursor = page.next_cursor;
        assert!(cursor.is_some());
    };
    assert!(
        matches!(outcome, Err(AdapterError::ResponseTooLarge)),
        "a turn that cannot reach its boundary within the bounded raw read must fail explicitly, got {outcome:?}"
    );
    server.abort();
}

/// A legacy App Server without `session.history_before_seq` cannot hand out a
/// projected continuation cursor, so the adapter cannot trim a page that grew
/// past the caller's message bound (here one step/end cancels two scheduled
/// retries seeded from an older page). Writing more messages than requested
/// would violate the wire bound Core enforces, and silently dropping rows
/// would break the continuation, so the read must fail explicitly.
#[tokio::test]
async fn legacy_history_page_above_the_requested_bound_fails_explicitly() {
    let home = TestHome::new();
    let server = home.serve_legacy_history(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let page = connection
        .read_history(&NativeSessionId("legacy-retry-history".into()), None, 2)
        .await;
    assert!(
        matches!(page, Err(AdapterError::ResponseTooLarge)),
        "a page above the requested bound must fail explicitly, got {page:?}"
    );
    server.abort();
}

/// A native read rejected with NOT_FOUND (for example a Session deleted in DSH
/// before Hub observed the deletion, or a stale cursor/target) is a definite
/// outcome. It must reach Hub as a typed rejection so the client gets
/// `not_found`/refresh guidance instead of an uncertain `unavailable` result
/// that invites retrying a deterministic failure.
#[tokio::test]
async fn missing_native_history_is_a_typed_rejection_not_an_uncertain_failure() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let error = connection
        .read_history(&NativeSessionId("missing-history".into()), None, 2)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdapterError::Rejected(RejectCode::NotFound)),
        "a native not-found read must stay a definite rejection, got {error:?}"
    );
    server.abort();
}

#[tokio::test]
async fn opaque_history_continuation_and_model_fallback_round_trip() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let pages = NativeSessionId("pages".into());
    let first = connection
        .read_history(&pages, Some(HistoryCursor("history-start".into())), 0)
        .await
        .unwrap();
    assert!(!first.complete);
    assert_eq!(first.messages.len(), 1);
    let second = connection
        .read_history(&pages, first.next_cursor, 2)
        .await
        .unwrap();
    assert!(second.complete);
    assert!(second.messages.is_empty());
    assert!(matches!(
        connection
            .read_history(&NativeSessionId("bad-history".into()), None, 2)
            .await,
        Err(AdapterError::Protocol(_))
    ));
    let forward = connection
        .read_history_at(
            &NativeSessionId("forward-history".into()),
            Some(HistoryCursor("seq:1".into())),
            Some(HistoryCursor("seq:5".into())),
            2,
        )
        .await
        .unwrap();
    assert_eq!(forward.head_cursor, Some(HistoryCursor("seq:5".into())));
    assert_eq!(forward.next_cursor, Some(HistoryCursor("seq:3".into())));
    assert!(!forward.complete);
    let model = connection
        .read_state(&NativeSessionId("no-next-model".into()))
        .await
        .unwrap();
    assert_eq!(model.selected_model.as_deref(), Some("fixture/last-used"));
    let send = NativeCommand::Send {
        request_id: "with-image".into(),
        session: NativeSessionId("session".into()),
        input: TurnInput::WithImages {
            text: "fixture".into(),
            images: vec![InputImage {
                media_type: "image/png".into(),
                name: "fixture.png".into(),
                data: b"abc".to_vec(),
            }],
        },
    };
    assert!(connection.execute(send).await.unwrap().is_confirmed());
    server.abort();
}

#[tokio::test]
async fn guards_pending_question_items_and_reports_unconfirmed_answer() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("session".into());
    let initial = connection
        .questions(Some(&session))
        .await
        .unwrap()
        .remove(0);
    let answer = QuestionAnswer {
        selected: vec![],
        free_text: Some("fixture".into()),
    };
    assert!(connection
        .answer_question(&initial, answer.clone())
        .await
        .unwrap()
        .is_unknown());
    for (native_id, guard, expected) in [
        (
            "non-batch",
            initial.native_guard.as_str(),
            RejectCode::InvalidRequest,
        ),
        (
            "other\u{1f}q",
            initial.native_guard.as_str(),
            RejectCode::Conflict,
        ),
        ("batch\u{1f}q", "stale", RejectCode::StaleTarget),
        (
            "batch\u{1f}missing",
            initial.native_guard.as_str(),
            RejectCode::NotFound,
        ),
    ] {
        let mut request = initial.clone();
        request.native_id = native_id.into();
        request.native_guard = guard.into();
        assert!(
            matches!(connection.answer_question(&request, answer.clone()).await.unwrap(),
            ExecutionOutcome::Rejected { code, .. } if code == expected)
        );
    }
    assert!(matches!(
        connection
            .questions(Some(&NativeSessionId("unavailable".into())))
            .await,
        Err(AdapterError::Transport(_))
    ));
    assert!(matches!(
        connection
            .questions(Some(&NativeSessionId("unsupported".into())))
            .await,
        Err(AdapterError::Unsupported)
    ));
    server.abort();
}

#[tokio::test]
async fn malformed_attachment_results_cannot_escape_handle_and_chunk_bounds() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("session".into());
    let reference = NativeAttachmentRef {
        attachment_id: "sha256:fixture".into(),
        media_type: "application/octet-stream".into(),
        width: Some(1),
        height: None,
        bytes: Some(5),
        name: Some("expired".into()),
    };
    assert!(matches!(
        connection.open_attachment(&session, &reference).await,
        Err(AdapterError::Protocol(_))
    ));
    assert!(matches!(
        connection.pull_attachment("never-opened", 0, 3).await,
        Err(AdapterError::AttachmentRejected(_))
    ));
    for (name, offset) in [
        ("non-base64", 0),
        ("wrong-length", 0),
        ("invalid-digest", 2),
    ] {
        let reference = NativeAttachmentRef {
            name: Some(name.into()),
            ..reference.clone()
        };
        let opened = connection
            .open_attachment(&session, &reference)
            .await
            .unwrap();
        assert!(matches!(
            connection
                .pull_attachment(&opened.native_handle, offset, 3)
                .await,
            Err(AdapterError::Protocol(_))
        ));
        connection
            .close_attachment(&opened.native_handle, true)
            .await
            .unwrap();
        assert!(matches!(
            connection
                .pull_attachment(&opened.native_handle, offset, 3)
                .await,
            Err(AdapterError::AttachmentRejected(_))
        ));
    }
    server.abort();
}

#[tokio::test]
async fn offline_profile_setup_reports_missing_incompatible_and_unreadable_packages() {
    let home = TestHome::new();
    std::fs::remove_file(home.profile.join("run/profile-id")).unwrap();
    let runner = home.dsh_script(
        r#"#!/bin/sh
set -eu
test "$1" = plugin
test "$2" = --profile
test "$3" = work
target="$DSH_HOME/profiles/$3/node_modules/@whalerein/dsh-app-server"
case "$4" in
  add)
    mkdir -p "$(dirname "$target")"
    if test -L "$target"; then rm "$target"; fi
    ln -s "$5" "$target"
    ;;
  remove) rm "$target" ;;
  *) exit 1 ;;
esac
"#,
        r#"@echo off
setlocal
if not "%~1"=="plugin" exit /b 2
if not "%~2"=="--profile" exit /b 2
if not "%~3"=="work" exit /b 2
set "target=%DSH_HOME%\profiles\%~3\node_modules\@whalerein\dsh-app-server"
if "%~4"=="remove" goto remove
if not "%~4"=="add" exit /b 2
if exist "%target%" rmdir /s /q "%target%"
xcopy "%~5\*" "%target%\" /e /i /y >nul
exit /b %errorlevel%
:remove
rmdir /s /q "%target%"
exit /b %errorlevel%
"#,
    );
    let config = home.config().with_dsh_bin(runner.to_str().unwrap());
    let adapter = DshAdapter::with_runtime(config.clone(), Some(home.run.clone())).unwrap();
    let row = adapter.discover().await.unwrap().remove(0);
    assert!(!row.live);
    assert_eq!(row.agent_key.len(), 64);
    assert!(matches!(
        adapter.install_plugin("../work").await,
        crate::InstallOutcome::Unsupported { .. }
    ));
    assert_eq!(
        adapter.app_server_health(&row).await.unwrap().state,
        AppServerState::Missing
    );
    assert!(adapter.apply_bundled_app_server(&row).await.unwrap());
    assert_eq!(
        adapter.app_server_health(&row).await.unwrap().state,
        AppServerState::Restart
    );
    assert!(adapter.apply_bundled_app_server(&row).await.is_err());
    assert_eq!(
        adapter.install_candidate_plugin(&row).await,
        crate::InstallOutcome::AlreadyInstalled
    );

    let manifest = home
        .profile
        .join("node_modules")
        .join(PLUGIN_PACKAGE)
        .join("package.json");
    std::fs::write(
        &manifest,
        format!(r#"{{"name":"{PLUGIN_PACKAGE}","version":"2.0.0","dshAppServerProtocol":2}}"#),
    )
    .unwrap();
    assert_eq!(
        adapter.app_server_health(&row).await.unwrap().state,
        AppServerState::Update
    );
    assert!(adapter.apply_bundled_app_server(&row).await.unwrap());
    std::fs::write(&manifest, b"damaged").unwrap();
    assert!(adapter
        .app_server_health(&row)
        .await
        .is_some_and(|health| health.state == AppServerState::Unhealthy && health.repairable));
    assert!(adapter.apply_bundled_app_server(&row).await.unwrap());
    adapter.uninstall_plugin("work").await.unwrap();
    assert_eq!(
        adapter.app_server_health(&row).await.unwrap().state,
        AppServerState::Missing
    );

    let mut outside = row.clone();
    outside.locator = Some("/fixture/outside".into());
    assert!(matches!(
        adapter.install_candidate_plugin(&outside).await,
        crate::InstallOutcome::Failed { .. }
    ));
    let missing_bin = config.with_dsh_bin("/fixture/dsh-not-found");
    let unavailable = DshAdapter::with_runtime(missing_bin, Some(home.run.clone())).unwrap();
    assert!(matches!(
        unavailable.install_plugin("work").await,
        crate::InstallOutcome::Failed { .. }
    ));
}

#[tokio::test]
async fn typed_wait_keeps_native_reasons_and_discovers_broker_input() {
    use whalerein_hub::{WaitInput, WaitReason};
    let home = TestHome::new();
    let _server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let discovered = adapter.discover().await.unwrap();
    let connection = adapter.attach(&discovered[0]).await.unwrap().connection;
    let state = connection
        .read_wait_state(&NativeSessionId("wait-approval".into()))
        .await
        .unwrap();
    assert!(state.active && state.running);
    assert_eq!(state.pending_input, [WaitInput::Approval]);
    for (id, reason, input) in [
        ("wait-idle", WaitReason::Idle, vec![]),
        (
            "wait-question",
            WaitReason::InputRequired,
            vec![WaitInput::Question],
        ),
        ("wait-running", WaitReason::Timeout, vec![]),
    ] {
        let (_keep, cancel) = tokio::sync::oneshot::channel();
        let observed = connection
            .wait_session(
                &NativeSessionId(id.into()),
                "fixture-wait",
                Duration::from_millis(25),
                cancel,
            )
            .await
            .unwrap();
        assert_eq!(observed.reason, reason);
        assert_eq!(observed.state.pending_input, input);
        assert!(observed.state.queue_available);
    }
    let (_keep, cancel) = tokio::sync::oneshot::channel();
    assert!(connection
        .wait_session(
            &NativeSessionId("wait-invalid".into()),
            "fixture-wait",
            Duration::from_millis(20),
            cancel,
        )
        .await
        .is_err());
    let (stop, cancel) = tokio::sync::oneshot::channel();
    stop.send(()).unwrap();
    assert!(connection
        .wait_session(
            &NativeSessionId("wait-running".into()),
            "fixture-cancelled",
            Duration::from_secs(1),
            cancel,
        )
        .await
        .is_err());
}

#[tokio::test]
async fn explicit_delivery_preserves_native_start_and_steer_semantics() {
    use whalerein_hub::DeliveryMode;
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let source = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&source).await.unwrap().connection;
    let send = |request_id: &str, session: &str, mode| {
        connection.execute(NativeCommand::Send {
            request_id: request_id.into(),
            session: NativeSessionId(session.into()),
            input: TurnInput::Deliver {
                text: "fixture".into(),
                images: Vec::new(),
                mode,
            },
        })
    };
    let busy = send("must-not-dispatch", "session", DeliveryMode::StartIfIdle)
        .await
        .unwrap();
    assert!(matches!(
        busy,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
    for (id, mode) in [
        ("start-idle", DeliveryMode::StartIfIdle),
        ("steer-without-turn", DeliveryMode::Steer),
    ] {
        assert!(matches!(
            send(id, "cold-queue", mode).await.unwrap(),
            ExecutionOutcome::Confirmed(_)
        ));
    }
    server.abort();
}

#[tokio::test]
async fn concurrent_queue_edits_read_each_native_version_once() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let source = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&source).await.unwrap().connection;
    let edit = |text: &str| {
        connection.execute(NativeCommand::QueueEdit {
            session: NativeSessionId("queue-race".into()),
            item: "queue:one".into(),
            text: text.into(),
        })
    };
    // Both requests reach the adapter together. The source advances its
    // version after each edit and rejects any stale expected version.
    let (first, second) = tokio::join!(edit("first"), edit("second"));
    for result in [first, second] {
        assert!(matches!(result.unwrap(), ExecutionOutcome::Confirmed(_)));
    }
    server.abort();
}

#[tokio::test]
async fn native_question_batches_keep_order_and_verify_admission() {
    use whalerein_hub::question::{BatchAnswerItem, NativeQuestionPhase};
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    assert!(connection.supports_question_batches());
    let fetched = connection
        .question_batches(&NativeSessionId("batch-questions".into()))
        .await
        .unwrap();
    assert_eq!(fetched.stamp.revision, 3);
    let [batch] = fetched.batches.as_slice() else {
        panic!("expected one native batch")
    };
    assert_eq!(batch.phase, NativeQuestionPhase::Continued);
    assert_eq!(
        batch
            .questions
            .iter()
            .map(|item| (&*item.id, item.multi_select))
            .collect::<Vec<_>>(),
        [("q1", false), ("q2", true)]
    );
    let answers = [
        BatchAnswerItem {
            id: "q2".into(),
            selected: vec!["B".into(), "A".into()],
            custom: None,
        },
        BatchAnswerItem {
            id: "q1".into(),
            selected: vec![],
            custom: Some("fixture".into()),
        },
    ];
    assert!(matches!(
        connection
            .answer_question_batch(batch, &answers, None)
            .await
            .unwrap(),
        ExecutionOutcome::Confirmed(_)
    ));
    let mut already_queued = batch.clone();
    already_queued.phase = NativeQuestionPhase::ReplyQueued;
    assert!(matches!(
        connection
            .answer_question_batch(&already_queued, &answers, None)
            .await
            .unwrap(),
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
    assert!(matches!(
        connection
            .question_batches(&NativeSessionId("session".into()))
            .await,
        Err(AdapterError::Protocol(_))
    ));
    let mut open = batch.clone();
    open.phase = NativeQuestionPhase::Open;
    let (cancel, receiver) = tokio::sync::oneshot::channel();
    drop(cancel);
    assert!(matches!(
        connection
            .answer_question_batch(&open, &answers, Some(receiver))
            .await
            .unwrap(),
        ExecutionOutcome::Unknown { .. }
    ));
    server.abort();
}

#[tokio::test]
async fn question_content_reassembles_only_matching_nonempty_chunks() {
    use whalerein_hub::question::{NativeQuestionContent, QUESTION_DETAIL_BYTES};

    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let source = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&source).await.unwrap().connection;
    let mut batch = connection
        .question_batches(&NativeSessionId("deferred-questions".into()))
        .await
        .unwrap()
        .batches
        .remove(0);
    assert!(batch.questions.is_empty());
    let content = batch.deferred_content.unwrap();
    let questions = connection.question_content(&batch, content).await.unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].question, "fixture");
    for guard in ["wrong-offset", "bad-base64", "empty-chunk"] {
        batch.native_guard = guard.into();
        assert!(matches!(
            connection.question_content(&batch, content).await,
            Err(AdapterError::Protocol(_))
        ));
    }
    let oversized = NativeQuestionContent {
        minimum_wire_bytes: QUESTION_DETAIL_BYTES + 1,
        ..content
    };
    assert!(matches!(
        connection.question_content(&batch, oversized).await,
        Err(AdapterError::ResponseTooLarge)
    ));
    let oversized_encoding = NativeQuestionContent {
        serialized_bytes: QUESTION_DETAIL_BYTES * 9,
        ..content
    };
    assert!(matches!(
        connection
            .question_content(&batch, oversized_encoding)
            .await,
        Err(AdapterError::ResponseTooLarge)
    ));
    assert!(matches!(
        connection
            .question_batches(&NativeSessionId("inconsistent-question-summary".into()))
            .await,
        Err(AdapterError::Protocol(_))
    ));
    server.abort();
}

#[tokio::test]
async fn retry_cancellation_survives_page_boundaries_and_matches_live_projection() {
    use crate::events::Projection;
    use crate::protocol::WireSessionEvent;

    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let source = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&source).await.unwrap().connection;

    let raw_events: Vec<WireSessionEvent> = serde_json::from_value(json!([
        {"type":"user/message","seq":1,"data":{"id":"m1","source":{"kind":"user"},"content":[{"type":"text","text":"prompt"}]}},
        {"type":"turn/start","seq":2,"data":{"turn":1}},
        {"type":"llm/retry","seq":3,"data":{"retryId":"r1","turn":1,"step":1}},
        {"type":"llm/retry","seq":4,"data":{"retryId":"r2","turn":1,"step":1}},
        {"type":"step/end","seq":5,"data":{"turn":1,"step":1}},
        {"type":"assistant/message","seq":6,"data":{"message":{"id":"m6","content":[{"type":"text","text":"done"}]}}}
    ]))
    .unwrap();
    let mut live = Projection::default();
    let live_ids: Vec<String> = raw_events
        .iter()
        .flat_map(|event| live.messages(event))
        .map(|message| message.message_id)
        .collect();
    assert_eq!(
        live_ids,
        [
            "m1",
            "notice-3",
            "notice-4",
            "notice-retry-cancelled-5-r1",
            "notice-retry-cancelled-5-r2",
            "m6",
        ]
    );

    // Reverse paging where a page boundary splits llm/retry (seq 3..4) from step/end (seq 5).
    let session = NativeSessionId("retry-split-history".into());
    for limit in [5, 2] {
        let mut cursor = None;
        let mut pages = Vec::new();
        loop {
            let page = connection
                .read_history(&session, cursor, limit)
                .await
                .unwrap();
            pages.push(page.messages);
            if page.complete {
                assert!(page.next_cursor.is_none());
                break;
            }
            cursor = page.next_cursor;
            assert!(cursor.is_some());
        }
        let paged_ids: Vec<String> = pages
            .into_iter()
            .rev()
            .flatten()
            .map(|message| message.message_id)
            .collect();
        assert_eq!(paged_ids, live_ids, "reverse limit={limit} must match live");
    }

    // Forward paging where after_seq splits llm/retry (seq 3..4) from step/end (seq 5).
    let forward = connection
        .read_history_at(
            &session,
            Some(HistoryCursor("seq:4".into())),
            Some(HistoryCursor("seq:6".into())),
            5,
        )
        .await
        .unwrap();
    let forward_ids: Vec<&str> = forward
        .messages
        .iter()
        .map(|message| message.message_id.as_str())
        .collect();
    assert_eq!(
        forward_ids,
        [
            "notice-retry-cancelled-5-r1",
            "notice-retry-cancelled-5-r2",
            "m6",
        ]
    );

    // Started retry split across three pages must NOT be cancelled at step/end.
    // With limit=1 only the newest message is returned (seeding retry state
    // across older pages); with limit=5 all three pages are folded into one
    // response without any cancellation notice.
    let started_page = connection
        .read_history(
            &NativeSessionId("retry-started-split-history".into()),
            None,
            1,
        )
        .await
        .unwrap();
    assert_eq!(
        started_page
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["m5"]
    );
    let started_full = connection
        .read_history(
            &NativeSessionId("retry-started-split-history".into()),
            None,
            5,
        )
        .await
        .unwrap();
    assert_eq!(
        started_full
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["notice-2", "notice-3", "m5"]
    );

    // Retry already cancelled by step/end on an older page must NOT be cancelled again at turn/end.
    let settled_page = connection
        .read_history(
            &NativeSessionId("retry-settled-split-history".into()),
            None,
            5,
        )
        .await
        .unwrap();
    assert_eq!(
        settled_page
            .messages
            .iter()
            .map(|message| message.message_id.as_str())
            .collect::<Vec<_>>(),
        ["notice-2", "notice-retry-cancelled-3-r1"]
    );

    server.abort();
}

#[tokio::test]
async fn watch_reuses_single_wildcard_approval_subscription_and_watch_activity_streams_events() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use whalerein_hub::ActivityEvent;

    let home = TestHome::new();
    let mut listener = home.listen(INCARNATION);
    let subscribe_calls = Arc::new(AtomicUsize::new(0));
    let subscribe_calls_server = Arc::clone(&subscribe_calls);
    let hello = json!({
        "protocol_version": 1, "server_version": "9.8.7", "dsh_version": "fixture",
        "profile": "work", "profile_id": PROFILE_ID, "profile_dir": home.profile,
        "dsh_home": home.home, "incarnation_id": INCARNATION,
        "capabilities": [
            "session.list", "session.watch", "session.unwatch",
            "session.watch_activity", "session.unwatch_activity",
            "approval.list", "approval.subscribe"
        ],
        "features": {
            "live_text": true, "live_reasoning": true, "tool_activity": true,
            "conversation_notices": true, "attachments": false
        }
    });
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(async move {
        while let Some(socket) = listener.accept().await {
            let hello = hello.clone();
            let subscribe_calls_server = Arc::clone(&subscribe_calls_server);
            let mut shutdown = shutdown_rx.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(socket);
                let mut lines = BufReader::new(reader).lines();
                let mut watch_seq = 0usize;
                loop {
                    let line = tokio::select! {
                        _ = shutdown.wait_for(|done| *done) => break,
                        line = lines.next_line() => match line {
                            Ok(Some(line)) => line,
                            _ => break,
                        },
                    };
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let method = request["method"].as_str().unwrap();
                    let params = &request["params"];
                    let result = match method {
                        "initialize" => hello.clone(),
                        "ping" => json!({"ok": true, "incarnation_id": INCARNATION}),
                        "session.watch" => {
                            watch_seq += 1;
                            json!({"watch_id": format!("w-{watch_seq}"), "baseline_seq": 1})
                        }
                        "session.unwatch" | "session.unwatch_activity" => json!({"ok": true}),
                        "approval.subscribe" => {
                            assert!(
                                params.get("session_id").is_none(),
                                "approval.subscribe must be a single connection-wide wildcard subscription"
                            );
                            let count = subscribe_calls_server.fetch_add(1, Ordering::SeqCst) + 1;
                            if count > 1 {
                                send(
                                    &mut writer,
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": request["id"],
                                        "error": {"code": -32013, "message": "limit_exceeded"}
                                    }),
                                )
                                .await;
                                continue;
                            }
                            let mut item = approval();
                            item["session_id"] = json!("session-0");
                            json!({"subscription_id": "sub-all", "pending": [item]})
                        }
                        "approval.list" => json!({"items": []}),
                        "session.watch_activity" => json!({"watch_id": "act-1"}),
                        other => panic!("unexpected method {other}"),
                    };
                    send(
                        &mut writer,
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": result}),
                    )
                    .await;

                    if method == "approval.subscribe" {
                        let mut other = approval();
                        other["approval_id"] = json!("approval-other");
                        other["session_id"] = json!("session-1");
                        send(
                            &mut writer,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "approval.changed",
                                "params": {"subscription_id": "sub-all", "kind": "asked", "approval": other}
                            }),
                        )
                        .await;
                        let mut mine = approval();
                        mine["approval_id"] = json!("approval-0");
                        mine["session_id"] = json!("session-0");
                        send(
                            &mut writer,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "approval.changed",
                                "params": {"subscription_id": "sub-all", "kind": "resolved", "approval": mine}
                            }),
                        )
                        .await;
                    } else if method == "session.watch_activity" {
                        for payload in [
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "turn_started"}),
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "questions_changed"}),
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "turn_ended", "committed": true}),
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "turn_ended", "committed": false}),
                        ] {
                            send(
                                &mut writer,
                                json!({"jsonrpc": "2.0", "method": "session.activity", "params": payload}),
                            )
                            .await;
                        }
                        let mut asked = approval();
                        asked["session_id"] = json!("session-19");
                        send(
                            &mut writer,
                            json!({
                                "jsonrpc": "2.0",
                                "method": "approval.changed",
                                "params": {"subscription_id": "sub-all", "kind": "asked", "approval": asked}
                            }),
                        )
                        .await;
                    }
                }
            });
        }
    });

    let adapter = home.adapter();
    let rows = adapter.discover().await.unwrap();
    let connection = adapter.attach(&rows[0]).await.unwrap().connection;
    assert!(!connection.is_closed());

    // Open 20 concurrent watches (> DSH's 16-subscription cap) and verify only
    // one connection-wide approval.subscribe({}) is issued.
    let mut streams = Vec::new();
    for i in 0..20 {
        let stream = connection
            .watch(
                &NativeSessionId(format!("session-{i}")),
                Interests {
                    conversation: true,
                    questions: true,
                    approvals: true,
                },
            )
            .await
            .expect("concurrent watch should never hit approval subscription cap");
        streams.push(stream);
    }
    assert_eq!(subscribe_calls.load(Ordering::SeqCst), 1);

    // session-0's watch must receive its pending approval and its resolved event,
    // ignoring session-1's approval without emitting a Gap.
    let first = streams[0].events.recv().await.unwrap();
    assert!(matches!(first, SourceEvent::ApprovalRequested(_)));
    let second = streams[0].events.recv().await.unwrap();
    assert!(
        matches!(second, SourceEvent::ApprovalResolved { ref native_id } if native_id == "approval-0"),
        "expected session-0 ApprovalResolved, got {second:?}"
    );

    // Connection-wide watch_activity receives turn boundaries, questions_changed,
    // and approval.changed via the single shared approval subscription.
    let mut activity = connection
        .watch_activity()
        .await
        .expect("watch_activity stream");
    assert_eq!(subscribe_calls.load(Ordering::SeqCst), 1);
    let target = NativeSessionId("session-19".into());
    assert_eq!(
        activity.recv().await,
        Some(ActivityEvent::RunPhaseChanged {
            session: target.clone(),
            running: true,
        })
    );
    assert_eq!(
        activity.recv().await,
        Some(ActivityEvent::AttentionChanged {
            session: target.clone(),
        })
    );
    assert_eq!(
        activity.recv().await,
        Some(ActivityEvent::TurnEnded {
            session: target.clone(),
            committed: true,
        })
    );
    assert_eq!(
        activity.recv().await,
        Some(ActivityEvent::TurnEnded {
            session: target.clone(),
            committed: false,
        })
    );
    assert_eq!(
        activity.recv().await,
        Some(ActivityEvent::AttentionChanged { session: target })
    );

    drop(streams);
    let _ = shutdown_tx.send(true);
    server.abort();
    // Dropping the server closes the socket so the transport flips to closed.
    for _ in 0..100 {
        if connection.is_closed() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        connection.is_closed(),
        "connection must report is_closed after peer disconnect"
    );
}
