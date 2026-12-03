#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinHandle;
use whalerein_hub::{
    AgentAdapter, Completeness, CreateRequest, Decision, ExecutionOutcome, Interests,
    NativeAttachmentRef, NativeCommand, NativeSessionId, NativeTurnId, QuestionAnswer, RejectCode,
    SourceEvent, TurnInput,
};

use crate::adapter::{AppServerState, DshAdapter, DshConfig};
use crate::discovery::{connect, instances};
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
        let temp = tempfile::Builder::new()
            .prefix("wr-dsh-")
            .tempdir_in("/tmp")
            .unwrap();
        let base = temp.path().canonicalize().unwrap();
        let run = base.join("run");
        std::fs::create_dir(&run).unwrap();
        permissions(&run, 0o700);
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

    fn adapter(&self) -> DshAdapter {
        let mut config = DshConfig::new(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../packages/dsh-app-server"),
        )
        .with_dsh_home(&self.home);
        config.bundle_cache = Some(self.home.join("cache"));
        DshAdapter::with_runtime(config, Some(self.run.clone())).unwrap()
    }

    fn socket_path(&self, incarnation: &str) -> PathBuf {
        self.run
            .join(format!("12345678-{}.sock", &incarnation[..8]))
    }

    fn previous_installed(&self) {
        let path = self
            .profile
            .join("node_modules")
            .join("@whalerein")
            .join(concat!("hub-dsh", "-bridge"));
        std::fs::create_dir_all(path).unwrap();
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
        let path = self.socket_path(incarnation);
        let listener = UnixListener::bind(&path).unwrap();
        permissions(&path, 0o600);
        let hello = json!({
            "protocol_version": 1, "server_version": "9.8.7", "dsh_version": "fixture",
            "profile": "work", "profile_id": PROFILE_ID, "profile_dir": self.profile,
            "dsh_home": self.home, "incarnation_id": incarnation,
            "capabilities": [
                "session.list", "session.create", "session.history", "session.state", "session.watch",
                "session.send", "session.cancel", "session.fork", "session.wait", "session.wait_state",
                "session.cancel_wait", "model.read", "model.list", "model.select", "queue.read",
                "queue.update", "question.list", "question.answer", "question.cancel",
                "approval.list", "approval.subscribe", "approval.decide", "attachment.open",
                "attachment.pull", "attachment.close"
            ],
            "features": {
                "live_text": true, "live_reasoning": true, "tool_activity": true,
                "conversation_notices": true, "attachments": true
            }
        });
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(serve_client(socket, hello.clone()));
            }
        })
    }
}

fn permissions(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

async fn send(writer: &mut (impl AsyncWrite + Unpin), value: Value) {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    writer.write_all(&bytes).await.unwrap();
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

async fn serve_client(socket: UnixStream, hello: Value) {
    let (reader, mut writer) = socket.into_split();
    let mut lines = BufReader::new(reader).lines();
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
                "items":[{"sessionId":"session","updatedAt":123,"cwd":"/fixture","projections":{"values":{"title":"Fixture"}}}],
                "next_cursor":"next","complete":true,
            }),
            "session.state" | "session.wait_state" => {
                json!({"state":{"active":true,"running":true,"turnId":"2"}})
            }
            "session.history" => json!({"events":[event()],"has_more":false}),
            "session.watch" => json!({"watch_id":"watch","baseline_seq":1,"live_epoch":"epoch"}),
            "session.unwatch" | "approval.unsubscribe" => json!({"ok":true}),
            "session.create" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["cwd"], "/fixture");
                json!({"session_id":"created","disposition":"created"})
            }
            "session.send" if params["request_id"] == "disconnect" => break,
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
            "session.wait" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                json!({"state":{"running":false}})
            }
            "session.cancel_wait" | "question.cancel" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                json!({"outcome":"cancelled"})
            }
            "model.list" => json!({
                "groups":[{"id":"fixture","models":[{"id":"model","reasoning":{"efforts":[{"id":"low"}],"defaultEffort":"low"}}]}],
            }),
            "model.read" => json!({"next":{"provider":"fixture","model":"model","effort":"low"}}),
            "model.select" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["effort"], "low");
                json!({"selected":{"provider":"fixture","model":"model","effort":"low"}})
            }
            "queue.read" => queue(),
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
            "question.list" => json!({"availability":"available","items":[{
                "question_id":"batch","session_id":"session","guard":"question-guard","version":1,
                "questions":[{"id":"q","question":"Fixture","options":[{"label":"Yes"}]},{"id":"q2","question":"Optional"}]
            }]}),
            "question.answer" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["question_id"], "batch");
                assert_eq!(params["guard"], "question-guard");
                assert_eq!(
                    params["answer"],
                    json!({"answers":[{"id":"q","selected":["Yes"]},{"id":"q2","selected":[]}]})
                );
                json!({"outcome":"confirmed"})
            }
            "attachment.open" => {
                assert_eq!(params["session_id"], "session");
                assert_eq!(params["attachment_ref"]["width"], 1);
                json!({
                    "handle":"attach","media_type":"application/octet-stream","name":"fixture","size":5,
                    "max_chunk_bytes":3,"expires_at_unix_ms":9_999_999_999_999i64,
                })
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
            send(&mut writer, json!({
                "jsonrpc":"2.0","method":"session.event",
                "params":{"watch_id":"watch","session_id":"session","seq":1,"event":{"type":"event","event":event()}}
            })).await;
            send(&mut writer, json!({
                "jsonrpc":"2.0","method":"session.gap",
                "params":{"watch_id":"watch","session_id":"session","latest_seq":1,"reason":"overflow"}
            })).await;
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
    assert_eq!(
        connection.models(&session).await.unwrap().models[0].efforts,
        ["low"]
    );
    assert_eq!(
        connection.queue(&session).await.unwrap().entries[0].text,
        "fixture"
    );
    let created = connection
        .create_session(CreateRequest {
            request_id: "create".into(),
            cwd: Some("/fixture".into()),
            workspace: None,
            preset: None,
        })
        .await
        .unwrap();
    assert_eq!(created.native_id.0, "created");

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
        NativeCommand::Fork {
            session: session.clone(),
            from_turn: Some(NativeTurnId("2".into())),
        },
        NativeCommand::SetModel {
            session: session.clone(),
            model: "fixture/model".into(),
            effort: Some("low".into()),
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

#[tokio::test]
async fn discovery_ignores_stale_sockets_and_reports_two_incarnations() {
    let home = TestHome::new();
    home.package_installed();
    let initial = home.serve(INCARNATION);
    let stale_path = home.run.join("old.sock");
    drop(UnixListener::bind(&stale_path).unwrap());
    permissions(&stale_path, 0o600);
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

    assert!(home.socket_path(INCARNATION).exists());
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
async fn discovery_fails_closed_on_previous_plugin_and_untrusted_paths() {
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
    permissions(&home.run, 0o755);
    assert!(instances(Some(&home.run)).await.is_err());
    permissions(&home.run, 0o700);
    let link = home.home.join("run-link");
    std::os::unix::fs::symlink(&home.run, &link).unwrap();
    assert!(instances(Some(&link)).await.is_err());
    permissions(&home.socket_path(INCARNATION), 0o660);
    assert!(instances(Some(&home.run)).await.unwrap().is_empty());
    server.abort();
}

#[tokio::test]
async fn rejects_incompatible_handshake_and_oversize_response() {
    let home = TestHome::new();
    let path = home.socket_path(INCARNATION);
    let listener = UnixListener::bind(&path).unwrap();
    permissions(&path, 0o600);
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let _ = BufReader::new(reader).lines().next_line().await.unwrap();
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32011,"message":"protocol_mismatch"}}),
        )
        .await;

        let (socket, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let _ = BufReader::new(reader).lines().next_line().await.unwrap();
        let _ = writer.write_all(&vec![b' '; MAX_FRAME_BYTES + 2]).await;
    });
    let endpoint = format!("unix://{}", path.display());
    assert!(connect(&home.run, &endpoint).await.is_err());
    assert!(connect(&home.run, &endpoint).await.is_err());
    server.await.unwrap();
}
