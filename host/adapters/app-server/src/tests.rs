#![cfg(any(unix, windows))]
// Process-wide environment variables are serialized by a standard mutex. Every
// test runtime here is current-thread, so holding the guard across an await only
// serializes the test body and never blocks the executor.
#![allow(clippy::await_holding_lock)]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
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
    AdapterError, AgentAdapter, Completeness, CreateRequest, Decision, DeliveryMode,
    ExecutionOutcome, HistoryCursor, InputImage, InstallState, Interests, MessageReplyEvidence,
    NativeAttachmentRef, NativeCommand, NativeSessionId, NativeTurnId, QuestionAnswer, RejectCode,
    RemotePathKind, RemotePathRef, SourceEvent, StagedFile, TurnInput,
};

use crate::adapter::{AppServerAdapter, AppServerConfig, AppServerState};
use crate::connection::AppServerConnection;
use crate::discovery::connect;
#[cfg(unix)]
use crate::discovery::instances;
use crate::installer::package_present;
use crate::protocol::MAX_FRAME_BYTES;
use crate::spec::{
    default_valid_profile_id, default_valid_profile_name, never_offline_miss, BundleDependency,
    BundleLayout, FileInstallSpec, InstallHooks, InstallStrategy, ProductSpec, SetupCandidate,
};

/// Product spec for the generic engine tests.
///
/// Every value differs from the product it stands in for on purpose: a product
/// literal leaking into the engine (package name, path, manifest key, channel,
/// projection) fails the fixtures instead of passing silently.
pub(crate) const TEST_SPEC: ProductSpec = ProductSpec {
    product: "test",
    display_name: "Test",
    endpoint_label: "Test bridge",
    projection: "whalerein/test/v1",
    home_envs: &["TEST_HOME"],
    home_dir_name: ".test",
    home_resolver: None,
    profiles_dir: "profiles",
    runtime_dir_name: "test",
    runtime_envs: &["TEST_APP_SERVER_RUN_DIR"],
    legacy_runtime_dirs: no_legacy_runtime_dirs,
    plugin_package: "@example/test-app-server",
    plugin_protocol_key: "testAppServerProtocol",
    plugin_protocol: 1,
    bundle_version: test_bundle_version,
    bundle_layout: &TEST_BUNDLE_LAYOUT,
    install: crate::spec::InstallStrategy::PackageManager,
    platform_supported: crate::spec::always_supported,
    binary_available: crate::spec::always_available,
    setup_candidate: None,
    legacy_packages: TEST_LEGACY_PACKAGES,
    executable_env: "TEST_HOME",
    executable: "test-app-server",
    plugin_command: test_plugin_command,
    ready_capability: "session.list",
    operation_map: TEST_OPERATION_MAP,
    bulk_methods: &[
        "session.state",
        "session.send",
        "queue.read",
        "queue.update",
    ],
    fenced_methods: &[
        "session.send",
        "session.cancel",
        "session.fork",
        "model.select",
        "queue.update",
        "approval.decide",
        "question.answer",
        "question.cancel",
    ],
    activity_channel: "session.activity",
    pipe_base: r"\\.\pipe\test-app-server-",
    pipe_executable_rel: "test-app-server-pipe.exe",
    install_hooks: &TEST_INSTALL_HOOKS,
};

pub(crate) fn test_spec() -> &'static ProductSpec {
    static SPEC: ProductSpec = TEST_SPEC;
    &SPEC
}

/// The shared kit the test plugin bundle depends on at runtime.
const TEST_KIT_PACKAGE: &str = "@example/test-kit";

const TEST_BUNDLE_DEPENDENCY: BundleDependency = BundleDependency {
    package: TEST_KIT_PACKAGE,
    sources: &["node_modules/@example/test-kit", "../test-kit"],
    files: &["package.json", "index.js"],
    directories: &[("src", "js")],
};

const TEST_BUNDLE_LAYOUT: BundleLayout = BundleLayout {
    files: &["index.js", "package.json", "cordis.patch.yml", "icon.svg"],
    directories: &[("src", "js"), ("locale", "json")],
    dependencies: &[TEST_BUNDLE_DEPENDENCY],
};

const TEST_LEGACY_PACKAGES: &[&str] = &["@example/test-legacy-bridge"];

const TEST_OPERATION_MAP: &[(&str, whalerein_hub::OperationKind)] = &[
    ("session.list", whalerein_hub::OperationKind::ListSessions),
    (
        "session.create",
        whalerein_hub::OperationKind::CreateSession,
    ),
    ("session.history", whalerein_hub::OperationKind::ReadHistory),
    ("session.state", whalerein_hub::OperationKind::ReadState),
    ("session.wait_ids", whalerein_hub::OperationKind::Wait),
    ("session.watch", whalerein_hub::OperationKind::Watch),
    ("session.send", whalerein_hub::OperationKind::Send),
    ("session.cancel", whalerein_hub::OperationKind::Interrupt),
    ("session.fork", whalerein_hub::OperationKind::Fork),
    ("model.list", whalerein_hub::OperationKind::ListModels),
    ("model.read", whalerein_hub::OperationKind::ReadModel),
    ("model.select", whalerein_hub::OperationKind::SetModel),
    ("approval.decide", whalerein_hub::OperationKind::Approve),
    (
        "question.answer",
        whalerein_hub::OperationKind::AnswerQuestion,
    ),
    ("queue.read", whalerein_hub::OperationKind::QueueList),
    ("queue.update", whalerein_hub::OperationKind::QueueEdit),
    ("queue.update", whalerein_hub::OperationKind::QueueRemove),
    ("queue.update", whalerein_hub::OperationKind::QueuePromote),
    (
        "attachment.open",
        whalerein_hub::OperationKind::AttachmentOpen,
    ),
    (
        "attachment.pull",
        whalerein_hub::OperationKind::AttachmentPull,
    ),
    (
        "attachment.close",
        whalerein_hub::OperationKind::AttachmentClose,
    ),
    (
        "commands.list",
        whalerein_hub::OperationKind::ListComposerCommands,
    ),
];

fn test_bundle_version() -> &'static str {
    "9.8.7"
}

fn test_plugin_command(profile: &str, action: &str, package: &str) -> Vec<String> {
    ["plugin", "--profile", profile, action, package]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn no_legacy_runtime_dirs() -> Vec<PathBuf> {
    Vec::new()
}

fn test_find_audit_id(_output: &str) -> Option<String> {
    None
}

fn test_legacy_conflict(profile: &std::path::Path) -> bool {
    TEST_LEGACY_PACKAGES
        .iter()
        .any(|package| package_present(profile, package))
}

fn no_minimum_version() -> Option<&'static str> {
    None
}

fn test_command_failure(_stdout: &str, stderr: &str) -> String {
    format!("The product plugin could not be installed: {stderr}")
}

const TEST_INSTALL_HOOKS: InstallHooks = InstallHooks {
    find_audit_id: test_find_audit_id,
    install_cache_prefix: "app-server-",
    restart_marker_prefix: "restart-",
    legacy_conflict: test_legacy_conflict,
    valid_profile_name: default_valid_profile_name,
    valid_profile_id: default_valid_profile_id,
    minimum_version: no_minimum_version,
    offline_command: None,
    is_offline_miss: never_offline_miss,
    command_failure: test_command_failure,
};

// ---------------------------------------------------------------------------
// Single-file install strategy fixture
// ---------------------------------------------------------------------------

/// Serializes the tests that mutate the file-copy product-home environment.
pub(crate) static FILE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

const FILE_BUNDLE_LAYOUT: BundleLayout = BundleLayout {
    files: &[],
    directories: &[],
    dependencies: &[],
};

const FILE_INSTALL: FileInstallSpec = FileInstallSpec {
    bundle_relative_file: "test-app-server.mjs",
    install_relative_path: "plugins/test-app-server.mjs",
    version_marker: "// test-plugin ",
};

const FILE_PROFILE_ID: &str = "44444444444444444444444444444444";

thread_local! {
    static FILE_PLATFORM: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    static FILE_BINARY: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

fn file_platform_supported() -> bool {
    FILE_PLATFORM.with(std::cell::Cell::get)
}

fn file_binary_available() -> bool {
    FILE_BINARY.with(std::cell::Cell::get)
}

fn file_bundle_version() -> &'static str {
    "7.6.5"
}

fn file_home_resolver() -> Option<PathBuf> {
    std::env::var_os("TEST_FILE_COPY_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn file_setup_candidate() -> Option<SetupCandidate> {
    Some(SetupCandidate {
        profile: "file".into(),
        locator: file_home_resolver().unwrap_or_else(|| PathBuf::from("/fixture/file-home")),
        label: "FileTest".into(),
    })
}

const FILE_TEST_SPEC: ProductSpec = ProductSpec {
    product: "filetest",
    display_name: "FileTest",
    endpoint_label: "FileTest bridge",
    projection: "whalerein/filetest/v1",
    home_envs: &[],
    home_dir_name: "",
    home_resolver: Some(file_home_resolver),
    profiles_dir: "profiles",
    runtime_dir_name: "filetest",
    runtime_envs: &[],
    legacy_runtime_dirs: no_legacy_runtime_dirs,
    plugin_package: "@example/filetest-app-server",
    plugin_protocol_key: "filetestAppServerProtocol",
    plugin_protocol: 1,
    bundle_version: file_bundle_version,
    bundle_layout: &FILE_BUNDLE_LAYOUT,
    install: InstallStrategy::FileCopy(&FILE_INSTALL),
    platform_supported: file_platform_supported,
    binary_available: file_binary_available,
    setup_candidate: Some(file_setup_candidate),
    legacy_packages: &[],
    executable_env: "",
    executable: "filetest",
    plugin_command: test_plugin_command,
    ready_capability: "session.list",
    operation_map: &[],
    bulk_methods: &[],
    fenced_methods: &[],
    activity_channel: "session.activity",
    pipe_base: "",
    pipe_executable_rel: "",
    install_hooks: &TEST_INSTALL_HOOKS,
};

pub(crate) fn file_spec() -> &'static ProductSpec {
    static SPEC: ProductSpec = FILE_TEST_SPEC;
    &SPEC
}

const PROFILE_ID: &str = "11111111111111111111111111111111";
const INCARNATION: &str = "22222222222222222222222222222222";
const SECOND: &str = "33333333333333333333333333333333";

/// Write a minimal copy of the shared kit the bundle depends on.
fn write_kit(directory: &Path) {
    std::fs::create_dir_all(directory.join("src").join("nested")).unwrap();
    std::fs::write(
        directory.join("package.json"),
        format!(r#"{{"name":"{TEST_KIT_PACKAGE}","version":"9.8.7"}}"#),
    )
    .unwrap();
    std::fs::write(directory.join("index.js"), b"export {};").unwrap();
    std::fs::write(directory.join("src/kit.js"), b"export {};").unwrap();
    std::fs::write(directory.join("src/nested/deep.js"), b"export {};").unwrap();
    std::fs::write(directory.join("src/ignored.txt"), b"ignored").unwrap();
}

struct TestHome {
    _temp: tempfile::TempDir,
    base: PathBuf,
    run: PathBuf,
    home: PathBuf,
    profile: PathBuf,
    bundle: PathBuf,
    /// Accepted fixture connections: one per live socket probe/handshake.
    handshakes: Arc<AtomicUsize>,
}

impl TestHome {
    fn new() -> Self {
        // Match the production short-directory requirement regardless of TMPDIR.
        #[cfg(unix)]
        let temp = tempfile::Builder::new()
            .prefix("wr-app-server-")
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
        let spec = test_spec();
        let home = base.join(spec.home_dir_name).join("custom");
        let profile = home.join(spec.profiles_dir).join("work");
        std::fs::create_dir_all(profile.join("run")).unwrap();
        std::fs::write(profile.join("run").join("profile-id"), PROFILE_ID).unwrap();
        let bundle = base.join("bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        for file in spec.bundle_layout.files {
            std::fs::write(bundle.join(file), b"fixture").unwrap();
        }
        for (directory, _extension) in spec.bundle_layout.directories {
            std::fs::create_dir(bundle.join(directory)).unwrap();
        }
        std::fs::write(
            bundle.join("package.json"),
            format!(
                r#"{{"name":"{}","version":"9.8.7","{}":1}}"#,
                spec.plugin_package, spec.plugin_protocol_key
            ),
        )
        .unwrap();
        std::fs::write(bundle.join("src/fixture.js"), b"export {};").unwrap();
        std::fs::write(bundle.join("locale/en.json"), b"{}").unwrap();
        // Both dependency layouts: packaged resources nest the kit inside the
        // bundle, the dev checkout keeps it next to the plugin package.
        write_kit(&bundle.join("node_modules").join(TEST_KIT_PACKAGE));
        write_kit(&base.join("test-kit"));
        Self {
            _temp: temp,
            base,
            run,
            home,
            profile,
            bundle,
            handshakes: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Accepted fixture socket connections so far.
    fn handshakes(&self) -> usize {
        self.handshakes.load(Ordering::SeqCst)
    }

    fn config(&self) -> AppServerConfig {
        let mut config =
            AppServerConfig::new(test_spec(), self.bundle.clone()).with_product_home(&self.home);
        config.bundle_cache = Some(self.home.join("cache"));
        config
    }

    fn adapter(&self) -> AppServerAdapter {
        AppServerAdapter::with_runtime(self.config(), Some(self.run.clone())).unwrap()
    }

    /// Local plugin-manager script that links or copies the prepared bundle
    /// into the profile.
    fn installer_script(&self) -> PathBuf {
        let spec = test_spec();
        let windows_package = spec.plugin_package.replace('/', r"\");
        let runner = self.plugin_script(
            &format!(
                r#"#!/bin/sh
set -eu
test "$1" = plugin
test "$2" = --profile
test "$3" = work
target="${0}/{1}/$3/node_modules/{2}"
case "$4" in
  add)
    rm -rf "$target"
    mkdir -p "$(dirname "$target")"
    ln -s "$5" "$target"
    ;;
  remove) rm "$target" ;;
  *) exit 1 ;;
esac
"#,
                spec.executable_env, spec.profiles_dir, spec.plugin_package
            ),
            &format!(
                r#"@echo off
setlocal
if not "%~1"=="plugin" exit /b 2
if not "%~2"=="--profile" exit /b 2
if not "%~3"=="work" exit /b 2
set "target=%{0}%\{1}\%~3\node_modules\{2}"
if "%~4"=="remove" goto remove
if not "%~4"=="add" exit /b 2
if exist "%target%" rmdir /s /q "%target%"
xcopy "%~5\*" "%target%\" /e /i /y >nul
exit /b %errorlevel%
:remove
rmdir /s /q "%target%"
exit /b %errorlevel%
"#,
                spec.executable_env, spec.profiles_dir, windows_package
            ),
        );
        runner
    }

    /// Adapter whose plugin-manager command is the local install script.
    fn installer_adapter(&self) -> AppServerAdapter {
        AppServerAdapter::with_runtime(
            self.config()
                .with_product_bin(self.installer_script().to_str().unwrap()),
            Some(self.run.clone()),
        )
        .unwrap()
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
        let name = format!("{}{}", test_spec().pipe_base, self.endpoint_id(incarnation));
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
            .join(TEST_LEGACY_PACKAGES[0]);
        std::fs::create_dir_all(path).unwrap();
    }

    fn plugin_script(&self, unix: &str, windows: &str) -> PathBuf {
        let (name, source) = if cfg!(windows) {
            ("fixture-product.cmd", windows.replace('\n', "\r\n"))
        } else {
            ("fixture-product", unix.to_owned())
        };
        let path = self.home.join(name);
        std::fs::write(&path, source).unwrap();
        #[cfg(unix)]
        permissions(&path, 0o700);
        path
    }

    fn package_installed(&self) {
        let spec = test_spec();
        let path = self.profile.join("node_modules").join(spec.plugin_package);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(
            path.join("package.json"),
            format!(
                r#"{{"name":"{}","version":"9.8.7","{}":1}}"#,
                spec.plugin_package, spec.plugin_protocol_key
            ),
        )
        .unwrap();
    }

    /// RFC v1 handshake result for the configured test identity.
    fn hello(&self, incarnation: &'static str) -> Value {
        json!({
            "protocol_version": 1,
            "server_version": "9.8.7",
            "product": test_spec().product,
            "display_name": test_spec().display_name,
            "projection": test_spec().projection,
            "profile": "work",
            "profile_id": PROFILE_ID,
            "profile_dir": self.profile,
            "home_dir": self.home,
            "incarnation_id": incarnation,
            "product_version": "9.8.7",
            "capabilities": [
                "session.list", "session.create", "session.history", "session.state",
                "session.watch", "session.send", "session.cancel", "session.fork",
                "session.wait", "session.wait_state", "session.cancel_wait",
                "session.wait_ids", "session.message_reply",
                "model.read", "model.list", "model.select", "queue.read", "queue.update",
                "question.list", "question.answer", "question.cancel",
                "question.answer_admission", "question.list_stamp",
                "question.abort_answer", "question.content",
                "approval.list", "approval.subscribe", "approval.decide",
                "attachment.open", "attachment.pull", "attachment.close",
                "commands.list", "session.send.staged_file", "session.send.remote_ref"
            ],
            "features": {
                "live_text": true, "live_reasoning": true, "tool_activity": true,
                "conversation_notices": true, "attachments": true
            }
        })
    }

    fn serve(&self, incarnation: &'static str) -> JoinHandle<()> {
        self.serve_with_hello(self.hello(incarnation))
    }

    fn serve_with_hello(&self, hello: Value) -> JoinHandle<()> {
        let incarnation = hello["incarnation_id"]
            .as_str()
            .expect("fixture incarnation")
            .to_owned();
        let mut listener = self.listen(&incarnation);
        let handshakes = Arc::clone(&self.handshakes);
        tokio::spawn(async move {
            while let Some(socket) = listener.accept().await {
                handshakes.fetch_add(1, Ordering::SeqCst);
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

async fn send_notification(writer: &mut (impl AsyncWrite + Unpin), method: &str, params: Value) {
    send(
        writer,
        json!({"jsonrpc": "2.0", "method": method, "params": params}),
    )
    .await;
}

fn history_message(id: &str, role: &str, text: &str) -> Value {
    json!({
        "message_id": id,
        "role": role,
        "authored_at_unix_ms": 1,
        "text": text,
        "blocks": [{"type": "text", "text": text}],
    })
}

fn history_result(
    messages: Value,
    head_seq: Option<i64>,
    next_cursor: Option<&str>,
    has_more: bool,
) -> Value {
    let mut result = json!({
        "messages": messages,
        "has_more": has_more,
        "projection_id": test_spec().projection,
    });
    if let Some(head) = head_seq {
        result["head_seq"] = json!(head);
    }
    if let Some(cursor) = next_cursor {
        result["next_cursor"] = json!(cursor);
    }
    result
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
        "running": true,
    })
}

/// The normalized notification stream a watch-decode fixture emits.
async fn send_watch_decode_fixture(
    writer: &mut (impl AsyncWrite + Unpin),
    watch_id: &str,
    session_id: &str,
) {
    let scope = |extra: Value| {
        let mut params = json!({"watch_id": watch_id, "session_id": session_id});
        for (name, value) in extra.as_object().unwrap() {
            params[name] = value.clone();
        }
        params
    };
    send_notification(
        writer,
        "history.batch",
        scope(json!({
            "cursor": "seq:2", "from": "seq:1",
            "messages": [history_message("m2", "assistant", "second")],
        })),
    )
    .await;
    send_notification(
        writer,
        "live.started",
        scope(json!({"attempt": "attempt-1", "turn": 1, "step": 2})),
    )
    .await;
    send_notification(
        writer,
        "live.delta",
        scope(json!({
            "attempt": "attempt-1", "block_id": "text-0", "kind": "text", "text": "he",
        })),
    )
    .await;
    send_notification(
        writer,
        "live.reset",
        scope(json!({
            "attempt": "attempt-1", "block_id": "reasoning-0", "kind": "reasoning",
            "text": "whole",
        })),
    )
    .await;
    send_notification(
        writer,
        "live.ended",
        scope(json!({
            "attempt": "attempt-1", "committed": true, "committed_seq": 2,
        })),
    )
    .await;
    send_notification(writer, "run_phase", scope(json!({"running": false}))).await;
    send_notification(
        writer,
        "history.reset",
        scope(json!({"reason": "source reset"})),
    )
    .await;
    send_notification(writer, "questions.changed", scope(json!({}))).await;
    send_notification(
        writer,
        "session.gap",
        scope(json!({"reason": "overflow", "latest_seq": 2})),
    )
    .await;
    // A malformed frame must fail closed instead of being dropped.
    send_notification(
        writer,
        "history.batch",
        json!({"watch_id": watch_id, "session_id": session_id, "messages": []}),
    )
    .await;
    // Another watch's frame is ignored.
    send_notification(
        writer,
        "history.batch",
        json!({
            "watch_id": "other", "session_id": session_id, "cursor": "seq:9",
            "messages": [history_message("m9", "assistant", "foreign")],
        }),
    )
    .await;
    send_notification(
        writer,
        "session.upserted",
        scope(json!({
            "session": {
                "session_id": session_id, "title": "Upserted", "updated_at_unix_ms": 3,
                "running": true, "queued_prompts": 1, "archived": false,
                "needs_confirmation": false,
            }
        })),
    )
    .await;
    send_notification(
        writer,
        "session.withdrawn",
        scope(json!({"session_id": session_id})),
    )
    .await;
    send_notification(
        writer,
        "queue.changed",
        scope(json!({
            "entries": [{
                "id": "queue:changed", "rpcId": "rpc-changed", "placement": "queued",
                "content": [{"type": "text", "text": "changed"}],
            }]
        })),
    )
    .await;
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
        let session_id = params["session_id"].as_str().unwrap_or_default();
        let response = match method {
            "initialize" => {
                assert_eq!(params["protocol_version"], 1);
                hello.clone()
            }
            "ping" => json!({"ok":true,"incarnation_id":hello["incarnation_id"]}),
            "session.list" if params["cursor"] == "next" => json!({"items":[],"complete":true}),
            "session.list" => json!({
                "items":[{
                    "session_id":"session","title":"Fixture","cwd":"/fixture",
                    "updated_at_unix_ms":123,"running":false,"queued_prompts":0,
                    "archived":false,"needs_confirmation":true,
                }],
                "next_cursor":"next","complete":true,
            }),
            "session.state" if session_id == "cold-queue" => {
                json!({"state":{"active":false,"running":false,"phase":"inactive"}})
            }
            "session.state" if session_id == "invalid-phase" => {
                json!({"state":{"active":true,"running":true,"phase":"paused"}})
            }
            "session.state" if session_id == "inconsistent-state" => {
                json!({"state":{"active":false,"running":true,"phase":"running"}})
            }
            "session.state" => {
                json!({"state":{"active":true,"running":true,"turn_id":"2","phase":"running"}})
            }
            "session.wait_state" if session_id == "cold-queue" => {
                json!({"state":{"active":false,"running":false,"queue_available":false,
                    "pending_input":[]}})
            }
            "session.wait_state" if session_id == "wait-approval" => {
                json!({"state":{"active":true,"running":true,"queue_available":true,
                    "pending_input":["approval"]}})
            }
            "session.wait_state" if session_id == "wait-question" => {
                json!({"state":{"active":true,"running":true,"queue_available":true,
                    "pending_input":["question","future"]}})
            }
            "session.wait_state" => {
                json!({"state":{"active":true,"running":true,"queue_available":true,
                    "pending_input":[]}})
            }
            "session.wait" if params.get("wait_id").is_some() => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                pending_waits.insert(params["wait_id"].as_str().unwrap().to_string());
                let (reason, running, pending) = match session_id {
                    "wait-idle" => ("idle", false, json!([])),
                    "wait-invalid" => ("invalid", true, json!([])),
                    "wait-approval" => ("input-required", true, json!(["approval"])),
                    "wait-question" => ("input-required", true, json!(["question", "future"])),
                    _ => ("timeout", true, json!([])),
                };
                json!({
                    "reason": reason,
                    "state": {"active":true,"running":running,"queue_available":true,
                        "pending_input":pending},
                    "output": {"ignored": "fixture"},
                })
            }
            "session.wait" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                json!({"state":{"running":false}})
            }
            "session.history" if session_id == "pages" && params["cursor"].is_null() => {
                assert_eq!(params["limit"], 1);
                history_result(
                    json!([history_message("original", "user", "fixture")]),
                    Some(3),
                    Some("opaque-fixture"),
                    true,
                )
            }
            "session.history" if session_id == "pages" && params["cursor"] == "history-start" => {
                assert_eq!(params["limit"], 1);
                history_result(
                    json!([history_message("original", "user", "fixture")]),
                    Some(3),
                    Some("opaque-fixture"),
                    true,
                )
            }
            "session.history" if session_id == "pages" => {
                assert_eq!(params["cursor"], "opaque-fixture");
                history_result(json!([]), None, None, false)
            }
            "session.history" if session_id == "forward-history" => {
                assert_eq!(params["cursor"], "seq:1");
                assert_eq!(params["through_seq"], 5);
                assert!(params["after_seq"].is_null());
                assert_eq!(params["limit"], 2);
                history_result(
                    json!([history_message("original", "user", "fixture")]),
                    Some(5),
                    Some("seq:3"),
                    true,
                )
            }
            "session.history" if session_id == "cut-history" => {
                assert_eq!(params["through_seq"], 3);
                history_result(json!([]), Some(3), None, false)
            }
            "session.history" if session_id == "bad-history" => {
                json!({"messages":[history_message("original", "user", "fixture")],
                    "has_more":true,"projection_id":test_spec().projection})
            }
            "session.history" if session_id == "oversize-history" => {
                let limit = params["limit"].as_u64().unwrap() as usize;
                let messages: Vec<Value> = (0..=limit)
                    .map(|index| history_message(&format!("m{index}"), "assistant", "fixture"))
                    .collect();
                history_result(json!(messages), Some(limit as i64), None, false)
            }
            "session.history" if session_id == "projection-mismatch-history" => {
                json!({"messages":[],"has_more":false,"projection_id":"whalerein/other/v1"})
            }
            "session.history" if session_id == "missing-history" => {
                send(
                    &mut writer,
                    json!({"jsonrpc":"2.0","id":request["id"],
                        "error":{"code":-32002,"message":"native target not found"}}),
                )
                .await;
                continue;
            }
            "session.history" => history_result(
                json!([history_message("original", "user", "fixture")]),
                Some(1),
                None,
                false,
            ),
            "session.message_reply" => match params["submitted_message_id"].as_str() {
                Some("submitted-committed") => json!({
                    "state":"committed","message_id":"answer",
                    "source_locator":"test:seq:4","projection_id":"whalerein/test/v1",
                }),
                Some("submitted-pending") => json!({"state":"pending"}),
                Some("submitted-input") => json!({
                    "state":"input_required","kinds":["approval","question","other"],
                }),
                Some("submitted-malformed") => json!({"state":"committed"}),
                _ => json!({"state":"uncertain"}),
            },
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
                    json!({"jsonrpc":"2.0","id":request["id"],
                        "error":{"code":code,"message":"fixture rejection"}}),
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
            "session.send" if params["request_id"] == "content-parts" => {
                assert_eq!(params["expected_incarnation_id"], hello["incarnation_id"]);
                assert_eq!(params["content"], "summarize these");
                assert_eq!(
                    params["attachments"],
                    json!([
                        {"type":"staged_file","path":"/fixture/staging/report.pdf",
                         "mediaType":"application/pdf","name":"report.pdf"},
                        {"type":"remote_ref","path":"/fixture/src/main.rs","kind":"file"},
                        {"type":"remote_ref","path":"/fixture/docs","kind":"directory"}
                    ])
                );
                assert!(params["mode"].is_null());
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
                "groups":[
                    {"id":"fixture","name":"Fixture provider","models":[
                        {"id":"model","name":"Fixture model",
                         "reasoning":{"efforts":[{"id":"low"}],"defaultEffort":"low"}},
                        {"id":"plain"}
                    ]},
                    {"id":"unnamed","models":[{"id":"unnamed-model"}]}
                ],
            }),
            "model.read" if session_id == "no-next-model" => json!({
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
            "queue.read" if session_id == "queue-race" => {
                let mut response = queue();
                response["version"] = json!(queue_revision.to_string());
                response
            }
            "queue.update" if session_id == "queue-race" => {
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
            "question.list" if session_id == "unavailable" => {
                json!({"availability":"unavailable","items":[]})
            }
            "question.list" if session_id == "unsupported" => {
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
            "question.list" if session_id == "deferred-questions" => {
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
            "question.list" if session_id == "inconsistent-question-summary" => {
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
            "question.list" if session_id == "batch-questions" => {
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
            "commands.list" => {
                match params.get("session_id").and_then(Value::as_str) {
                    // The session is optional on the wire; when named it must
                    // be forwarded verbatim.
                    None => {}
                    Some("session") => {}
                    Some("bad-catalog") => {
                        assert_eq!(params["session_id"], "bad-catalog");
                    }
                    Some("unknown-kind-catalog") => {
                        assert_eq!(params["session_id"], "unknown-kind-catalog");
                    }
                    Some("duplicate-catalog") => {
                        assert_eq!(params["session_id"], "duplicate-catalog");
                    }
                    Some(other) => panic!("unexpected command catalog session {other}"),
                }
                match params.get("session_id").and_then(Value::as_str) {
                    Some("bad-catalog") => {
                        json!({"entries":[{"id":"","triggerName":"","description":"","kind":"command"}]})
                    }
                    Some("unknown-kind-catalog") => {
                        json!({"entries":[{"id":"entry:1","triggerName":"one","description":"","kind":"widget"}]})
                    }
                    Some("duplicate-catalog") => json!({"entries":[
                        {"id":"entry:1","triggerName":"one","description":"","kind":"command"},
                        {"id":"entry:1","triggerName":"two","description":"","kind":"skill"}
                    ]}),
                    _ => json!({"entries":[
                        {"id":"command:compact","triggerName":"compact",
                         "description":"Compact the conversation","kind":"command","instant":true},
                        {"id":"skill:review","triggerName":"review",
                         "description":"Review the diff","kind":"skill","instant":false}
                    ]}),
                }
            }
            method => panic!("unexpected fixture method {method}"),
        };
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":request["id"],"result":response}),
        )
        .await;
        if method == "session.watch" {
            let session = params["session_id"].as_str().unwrap_or_default();
            let watch_id = response["watch_id"].as_str().unwrap_or("watch");
            if session == "watch-decode" {
                send_watch_decode_fixture(&mut writer, watch_id, session).await;
            } else {
                send_notification(
                    &mut writer,
                    "history.batch",
                    json!({
                        "watch_id": "watch", "session_id": "session", "cursor": "seq:2",
                        "from": "seq:1", "messages": [history_message("m2", "assistant", "second")],
                    }),
                )
                .await;
                send_notification(
                    &mut writer,
                    "session.gap",
                    json!({"watch_id": "watch", "session_id": "session", "latest_seq": 1,
                        "reason": "overflow"}),
                )
                .await;
            }
        } else if method == "approval.subscribe" {
            send_notification(
                &mut writer,
                "approval.changed",
                json!({"subscription_id":"approvals","kind":"resolved","approval":approval()}),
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
    assert_eq!(first.sessions[0].updated_at_unix_ms, 123);
    assert_eq!(first.sessions[0].cwd.as_deref(), Some("/fixture"));
    assert_eq!(
        first.sessions[0].scope.store_id.as_deref(),
        Some(PROFILE_ID),
        "normalized inventory rows still carry registration proof"
    );
    assert!(
        first.sessions[0].needs_confirmation,
        "the adapter must carry normalized pending confirmation into the inventory"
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
    assert_eq!(state.phase, "running");
    assert_eq!(state.selected_model.as_deref(), Some("fixture/model"));
    assert_eq!(state.turn, Some(NativeTurnId("2".into())));
    let catalog = connection.models(&session).await.unwrap();
    assert_eq!(catalog.groups[0].id, "fixture");
    assert_eq!(catalog.groups[0].models[0].id, "model");
    assert_eq!(catalog.groups[0].models[0].efforts, ["low"]);
    let snapshot = connection.queue(&session).await.unwrap();
    assert!(snapshot.available && snapshot.running);
    assert_eq!(snapshot.entries[0].text, "fixture");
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
    assert_eq!(watch.baseline, Some(HistoryCursor("seq:1".into())));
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
            SourceEvent::HistoryBatch { from, messages, .. } => {
                history = true;
                assert_eq!(from, Some(HistoryCursor("seq:1".into())));
                assert_eq!(messages[0].message_id, "m2");
            }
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

/// An abrupt peer/process close ends the adapter watch stream without
/// fabricating a `SessionWithdrawn`: the Hub transport owns the interruption
/// policy and turns the stream end into a non-terminal `Reset` so Core
/// reconnects. Only an explicit source withdrawal may mark a session deleted.
#[tokio::test]
async fn watch_stream_ends_without_withdrawal_when_peer_closes_abruptly() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    // The fixture scopes its watch notifications to session `session`.
    let session = NativeSessionId("session".into());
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
    let mut history = false;
    let mut gap = false;
    // Normal notifications first: the fixture streams a history batch and a gap.
    for _ in 0..2 {
        let event = tokio::time::timeout(Duration::from_secs(1), watch.events.recv())
            .await
            .unwrap()
            .expect("watch closed before the fixture notifications");
        match event {
            SourceEvent::HistoryBatch { .. } => history = true,
            SourceEvent::Gap { .. } => gap = true,
            SourceEvent::SessionWithdrawn { .. } => {
                panic!("adapter fabricated a withdrawal before the peer closed")
            }
            other => panic!("unexpected event before close: {other:?}"),
        }
    }
    assert!(history && gap);
    // The peer breaks the connection without any `session.withdrawn` frame.
    let lost = connection
        .execute(NativeCommand::Send {
            request_id: "disconnect".into(),
            session,
            input: TurnInput::Text("fixture".into()),
        })
        .await
        .unwrap();
    assert!(lost.is_unknown());
    let mut remaining = Vec::new();
    loop {
        let next = tokio::time::timeout(Duration::from_secs(2), watch.events.recv())
            .await
            .expect("watch stream must end after an abrupt peer close");
        match next {
            None => break,
            Some(event) => remaining.push(event),
        }
    }
    assert!(
        !remaining
            .iter()
            .any(|event| matches!(event, SourceEvent::SessionWithdrawn { .. })),
        "abrupt peer close must not be reported as a withdrawal: {remaining:?}"
    );
    assert!(!connection.probe_live().await);
    server.abort();
}

/// Every RFC v1 watch notification decodes into the matching source event, a
/// malformed frame becomes a scoped gap, and another watch's frames are ignored.
#[tokio::test]
async fn watch_normalized_notifications_decode_and_malformed_frames_become_gaps() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("watch-decode".into());
    let mut watch = connection
        .watch(
            &session,
            Interests {
                conversation: true,
                questions: true,
                approvals: false,
            },
        )
        .await
        .unwrap();
    let mut events = Vec::new();
    for _ in 0..13 {
        let event = tokio::time::timeout(Duration::from_secs(1), watch.events.recv())
            .await
            .unwrap()
            .expect("watch closed before the fixture stream ended");
        events.push(event);
    }
    assert!(matches!(
        &events[0],
        SourceEvent::HistoryBatch { from: Some(from), messages, cursor, .. }
            if from.0 == "seq:1" && cursor.0 == "seq:2" && messages[0].message_id == "m2"
    ));
    assert!(matches!(
        &events[1],
        SourceEvent::Live {
            update: whalerein_hub::LiveUpdate::Started { turn: 1, step: 2 },
            ..
        }
    ));
    assert!(matches!(
        &events[2],
        SourceEvent::Live {
            update: whalerein_hub::LiveUpdate::Delta { block_id, kind, text },
            ..
        } if block_id == "text-0"
            && *kind == whalerein_hub::LiveBlockKind::Text
            && text == "he"
    ));
    assert!(matches!(
        &events[3],
        SourceEvent::Live {
            update: whalerein_hub::LiveUpdate::Reset { block_id, kind, text },
            ..
        } if block_id == "reasoning-0"
            && *kind == whalerein_hub::LiveBlockKind::Reasoning
            && text == "whole"
    ));
    assert!(matches!(
        &events[4],
        SourceEvent::Live {
            update: whalerein_hub::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(2)
            },
            ..
        }
    ));
    assert!(matches!(
        &events[5],
        SourceEvent::RunPhaseChanged { running: false, .. }
    ));
    assert!(matches!(
        &events[6],
        SourceEvent::HistoryReset { reason, .. } if reason == "source reset"
    ));
    assert!(matches!(&events[7], SourceEvent::QuestionsChanged { .. }));
    assert!(matches!(
        &events[8],
        SourceEvent::Gap { reason, .. } if reason == "overflow"
    ));
    assert!(matches!(
        &events[9],
        SourceEvent::Gap { reason, .. } if reason == "invalid-history-batch"
    ));
    assert!(matches!(
        &events[10],
        SourceEvent::SessionUpserted(summary)
            if summary.native_id.0 == "watch-decode"
                && summary.title == "Upserted"
                && summary.queued_prompts == 1
    ));
    assert!(matches!(
        &events[11],
        SourceEvent::SessionWithdrawn { native_id } if native_id.0 == "watch-decode"
    ));
    assert!(matches!(
        &events[12],
        SourceEvent::QueueChanged { entries, .. }
            if entries[0].native_id == "queue:changed" && entries[0].text == "changed"
    ));
    server.abort();
}

/// A dropped broadcast notification must surface as the overflow gap and the
/// next batch must still decode (the watch resynchronizes from history).
#[tokio::test]
async fn watch_lag_reports_overflow_and_resumes() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (client_io, server_io) = tokio::io::duplex(4096);
    let server_task = tokio::spawn(async move {
        let (read_half, mut write_half) = tokio::io::split(server_io);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        if reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let request: Value = serde_json::from_str(&line).unwrap();
            let response = json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "result": {
                    "protocol_version": crate::protocol::PROTOCOL_VERSION,
                    "server_version": "9.8.7",
                    "product": test_spec().product,
                    "display_name": test_spec().display_name,
                    "projection": test_spec().projection,
                    "profile": "work",
                    "profile_id": PROFILE_ID,
                    "profile_dir": "/tmp/profile",
                    "home_dir": "/tmp/product",
                    "incarnation_id": INCARNATION,
                    "capabilities": [],
                    "features": {
                        "live_text": true, "live_reasoning": true, "tool_activity": true,
                        "conversation_notices": true, "attachments": true
                    }
                }
            });
            let mut payload = serde_json::to_string(&response).unwrap();
            payload.push('\n');
            let _ = write_half.write_all(payload.as_bytes()).await;
        }
        // Keep the pipe open until the client drops it.
        let _ = reader.read_line(&mut line).await;
    });

    let (rpc, _) = crate::transport::Transport::initialize(client_io)
        .await
        .unwrap();
    let (notif_tx, notif_rx) = tokio::sync::broadcast::channel(1);
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(16);
    let watch = crate::connection::Watch {
        id: "watch".into(),
        session: NativeSessionId("session".into()),
        scope: "scope".into(),
        registration: "registration".into(),
        approval_id: None,
        interests: Interests {
            conversation: true,
            questions: false,
            approvals: false,
        },
    };
    let watch_task =
        tokio::spawn(watch.run(std::sync::Arc::clone(&rpc), notif_rx, event_tx, Vec::new()));

    // Fill the capacity-1 broadcast channel so Watch::run sees RecvError::Lagged.
    for seq in 1..=4 {
        let _ = notif_tx.send(crate::protocol::Notification {
            method: "history.batch".into(),
            params: json!({
                "watch_id": "watch", "session_id": "session", "cursor": format!("seq:{seq}"),
                "messages": [],
            }),
        });
    }
    let gap = event_rx.recv().await.expect("overflow gap");
    assert!(matches!(
        gap,
        SourceEvent::Gap { ref reason, .. } if reason == "app-server-watch-overflow"
    ));

    // The next notification decodes normally after the gap.
    notif_tx
        .send(crate::protocol::Notification {
            method: "history.batch".into(),
            params: json!({
                "watch_id": "watch", "session_id": "session", "cursor": "seq:10",
                "messages": [history_message("m10", "user", "after lag")],
            }),
        })
        .unwrap();
    let batch = loop {
        let event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("batch after gap")
            .expect("watch closed");
        if matches!(
            &event,
            SourceEvent::HistoryBatch { cursor, .. } if cursor.0 == "seq:10"
        ) {
            break event;
        }
    };
    match batch {
        SourceEvent::HistoryBatch {
            from,
            messages,
            cursor,
            ..
        } => {
            assert_eq!(from, None);
            assert_eq!(cursor.0, "seq:10");
            assert_eq!(messages[0].message_id, "m10");
        }
        other => panic!("expected HistoryBatch, got {other:?}"),
    }

    drop(event_rx);
    rpc.close();
    let _ = watch_task.await;
    let _ = server_task.await;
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
async fn list_enrichment_reuses_the_discovery_handshake() {
    let home = TestHome::new();
    home.package_installed();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        home.handshakes(),
        1,
        "discovery probes each live socket once"
    );

    // This is the exact pair `source_views` performs: discover() to build the
    // rows, then `app_server_healths` to enrich their App Server state.
    let health = adapter.app_server_healths(&[&rows[0]]).await.unwrap();
    assert_eq!(
        health[0].as_ref().map(|item| item.state),
        Some(AppServerState::Ready)
    );
    assert_eq!(
        home.handshakes(),
        1,
        "list enrichment must reuse the discovery handshake instead of probing again"
    );

    // The cached discovery result is single-use: a later health read still
    // re-probes so readiness cannot go stale.
    let refreshed = adapter.app_server_healths(&[&rows[0]]).await.unwrap();
    assert_eq!(
        refreshed[0].as_ref().map(|item| item.state),
        Some(AppServerState::Ready)
    );
    assert_eq!(home.handshakes(), 2, "a later health read probes freshly");
    server.abort();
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
    assert!(instances(test_spec(), Some(&home.run)).await.is_err());
    permissions(&home.run, 0o700);
    let link = home.home.join("run-link");
    std::os::unix::fs::symlink(&home.run, &link).unwrap();
    assert!(instances(test_spec(), Some(&link)).await.is_err());
    permissions(&home.endpoint_path(INCARNATION), 0o660);
    assert!(instances(test_spec(), Some(&home.run))
        .await
        .unwrap()
        .is_empty());
    server.abort();
}

/// A pre-v1 plugin (no `product`/`projection`/`home_dir`), a foreign product
/// and a foreign projection must all fail the handshake instead of attaching.
#[tokio::test]
async fn stale_or_foreign_handshakes_are_rejected() {
    let home = TestHome::new();
    let base = home.hello(INCARNATION);
    let mut wrong_product = base.clone();
    wrong_product["product"] = json!("other");
    let mut wrong_projection = base.clone();
    wrong_projection["projection"] = json!("whalerein/other/v1");
    let mut wrong_version = base.clone();
    wrong_version["protocol_version"] = json!(2);
    let mut missing_identity = base.clone();
    missing_identity
        .as_object_mut()
        .unwrap()
        .remove("display_name");
    let mut relative_profile = base.clone();
    relative_profile["profile_dir"] = json!("relative/profile");
    let mut relative_home = base.clone();
    relative_home["home_dir"] = json!("relative/home");
    let stale = json!({
        "protocol_version": 1, "server_version": "0.0.1", "profile": "work",
        "profile_id": PROFILE_ID, "profile_dir": home.profile,
        "dsh_home": home.home, "incarnation_id": INCARNATION,
        "capabilities": ["session.list"],
        "features": {"live_text": false, "live_reasoning": false, "tool_activity": false,
            "conversation_notices": false, "attachments": false},
    });
    let payloads = [
        stale,
        wrong_product,
        wrong_projection,
        wrong_version,
        missing_identity,
        relative_profile,
        relative_home,
    ];
    let mut listener = home.listen(INCARNATION);
    let server = tokio::spawn(async move {
        for payload in payloads {
            let Some(socket) = listener.accept().await else {
                break;
            };
            let (reader, mut writer) = tokio::io::split(socket);
            let mut lines = BufReader::new(reader).lines();
            let Ok(Some(line)) = lines.next_line().await else {
                break;
            };
            let request: Value = serde_json::from_str(&line).unwrap();
            send(
                &mut writer,
                json!({"jsonrpc":"2.0","id":request["id"],"result":payload}),
            )
            .await;
            while let Ok(Some(_)) = lines.next_line().await {}
        }
    });
    for attempt in 0..7 {
        assert!(
            connect(test_spec(), &home.run, &home.endpoint(INCARNATION))
                .await
                .is_err(),
            "handshake attempt {attempt} must be rejected"
        );
    }
    server.await.unwrap();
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
    assert!(connect(test_spec(), &home.run, &endpoint).await.is_err());
    assert!(connect(test_spec(), &home.run, &endpoint).await.is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn apply_dual_plugin_repair_requires_a_new_incarnation() {
    let home = TestHome::new();
    home.package_installed();
    let old = home.serve(INCARNATION);
    let spec = test_spec();
    let runner = home.plugin_script(
        &format!(
            r#"#!/bin/sh
set -eu
test "$1" = plugin
test "$2" = --profile
test "$3" = work
test "$4" = remove
rmdir "${0}/{1}/$3/node_modules/$5"
"#,
            spec.executable_env, spec.profiles_dir
        ),
        &format!(
            r#"@echo off
setlocal
if not "%~1"=="plugin" exit /b 2
if not "%~2"=="--profile" exit /b 2
if not "%~3"=="work" exit /b 2
if not "%~4"=="remove" exit /b 2
rmdir "%{0}%\{1}\%~3\node_modules\%~5"
exit /b %errorlevel%
"#,
            spec.executable_env, spec.profiles_dir
        ),
    );
    let config = home.config().with_product_bin(runner.to_str().unwrap());
    let adapter = AppServerAdapter::with_runtime(config.clone(), Some(home.run.clone())).unwrap();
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

    let reloaded = AppServerAdapter::with_runtime(config, Some(home.run.clone())).unwrap();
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

/// DSH/package-manager health must compare the plugin the live process
/// actually runs (`server_version`) with the bundled package version, exactly
/// like the single-file health path: a stale running plugin is never `Ready`
/// and never attachable. A non-legacy update repair must also fence the old
/// incarnation so it cannot be re-attached until a new current incarnation
/// appears.
#[tokio::test]
async fn live_package_health_compares_running_plugin_version_and_fences_attach() {
    let home = TestHome::new();
    let spec = test_spec();
    let bundled = (spec.bundle_version)();
    let manifest = home
        .profile
        .join("node_modules")
        .join(spec.plugin_package)
        .join("package.json");
    let write_manifest = |version: &str| {
        std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        std::fs::write(
            &manifest,
            format!(
                r#"{{"name":"{}","version":"{version}","{}":1}}"#,
                spec.plugin_package, spec.plugin_protocol_key
            ),
        )
        .unwrap();
    };

    // Stale installed manifest + stale running plugin -> Update (repairable),
    // and the stale incarnation is not attachable.
    write_manifest("0.0.1");
    let mut stale_hello = home.hello(INCARNATION);
    stale_hello["server_version"] = json!("0.0.1");
    let stale_server = home.serve_with_hello(stale_hello);
    let adapter = home.adapter();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(
        health.state,
        AppServerState::Update,
        "stale installed+running plugin must report Update: {health:?}"
    );
    assert!(health.repairable);
    assert_eq!(health.installed_version.as_deref(), Some("0.0.1"));
    assert_eq!(health.running_version.as_deref(), Some("0.0.1"));
    assert!(
        health
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains(bundled)),
        "update detail must name the bundled version: {health:?}"
    );
    assert!(
        adapter.attach(&rows[0]).await.is_err(),
        "a stale running plugin must not be attachable"
    );

    // Installed plugin current, but the live process still runs the old
    // plugin -> Restart (not repairable), and attach stays refused.
    write_manifest(bundled);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(
        health.state,
        AppServerState::Restart,
        "current install with stale running plugin must report Restart: {health:?}"
    );
    assert!(!health.repairable);
    assert_eq!(health.installed_version.as_deref(), Some(bundled));
    assert_eq!(health.running_version.as_deref(), Some("0.0.1"));
    assert!(
        health
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("Restart")),
        "restart detail must tell the owner to restart: {health:?}"
    );
    assert!(
        adapter.attach(&rows[0]).await.is_err(),
        "an old incarnation predating the current install must not attach"
    );
    stale_server.abort();
    let _ = stale_server.await;
    let _ = std::fs::remove_file(home.endpoint_path(INCARNATION));

    // A current plugin process is Ready and attachable.
    let current_server = home.serve(INCARNATION);
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].install, whalerein_hub::InstallState::Installed);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Ready, "{health:?}");
    assert!(!health.repairable);
    assert_eq!(health.installed_version.as_deref(), Some(bundled));
    assert_eq!(health.running_version.as_deref(), Some(bundled));
    assert!(adapter.attach(&rows[0]).await.is_ok());
    current_server.abort();
    let _ = current_server.await;
    let _ = std::fs::remove_file(home.endpoint_path(INCARNATION));

    // Non-legacy update repair: stale installed manifest + stale running
    // process. Repair installs the current bundle and fences the old
    // incarnation; until a new current incarnation appears it stays Restart
    // and unattachable.
    write_manifest("0.0.1");
    let mut stale_hello = home.hello(INCARNATION);
    stale_hello["server_version"] = json!("0.0.1");
    let old_server = home.serve_with_hello(stale_hello);
    let adapter = home.installer_adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    assert_eq!(
        adapter.app_server_health(&row).await.unwrap().state,
        AppServerState::Update
    );
    let restart_required = adapter.apply_bundled_app_server(&row).await.unwrap();
    assert!(restart_required, "repair must require a DSH restart");
    let marker_dir = home.home.join("cache");
    let marked = std::fs::read_dir(&marker_dir)
        .unwrap()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("restart-"))
        })
        .any(|entry| {
            std::fs::read_to_string(entry.path())
                .unwrap_or_default()
                .lines()
                .any(|line| line == INCARNATION)
        });
    assert!(
        marked,
        "a live non-legacy update repair must fence the old incarnation"
    );
    let reloaded = home.installer_adapter();
    let stale = reloaded.discover().await.unwrap().remove(0);
    assert_eq!(
        reloaded.app_server_health(&stale).await.unwrap().state,
        AppServerState::Restart
    );
    assert!(
        reloaded.attach(&stale).await.is_err(),
        "the old incarnation must not attach after a non-legacy update repair"
    );
    old_server.abort();
    let _ = old_server.await;
    let _ = std::fs::remove_file(home.endpoint_path(INCARNATION));
    let new_server = home.serve(SECOND);
    let clean = reloaded.discover().await.unwrap().remove(0);
    assert_eq!(
        reloaded.app_server_health(&clean).await.unwrap().state,
        AppServerState::Ready
    );
    assert!(reloaded.attach(&clean).await.is_ok());
    new_server.abort();
}

#[tokio::test]
async fn passive_wait_and_explicit_cancel_are_on_the_same_rpc_session() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let attached = adapter.attach(&row).await.unwrap();
    let native = connect(test_spec(), &home.run, &row.endpoint.descriptor)
        .await
        .unwrap();
    let connection = AppServerConnection::new(
        test_spec(),
        attached.identity,
        attached.capabilities,
        native,
    );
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
    let native = connect(test_spec(), &home.run, &home.endpoint(INCARNATION))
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
async fn message_reply_evidence_decodes_from_normalized_results() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("session".into());
    assert_eq!(
        connection
            .read_message_reply(&session, "submitted-committed")
            .await
            .unwrap(),
        MessageReplyEvidence::Committed {
            message_id: "answer".into(),
            source_locator: "test:seq:4".into(),
            projection_id: "whalerein/test/v1".into(),
        }
    );
    for (submitted, expected) in [
        ("submitted-pending", MessageReplyEvidence::Pending),
        ("submitted-uncertain", MessageReplyEvidence::Uncertain),
        (
            "submitted-input",
            MessageReplyEvidence::InputRequired {
                kinds: vec![
                    whalerein_hub::MessageInputKind::Approval,
                    whalerein_hub::MessageInputKind::Question,
                    whalerein_hub::MessageInputKind::Other,
                ],
            },
        ),
    ] {
        assert_eq!(
            connection
                .read_message_reply(&session, submitted)
                .await
                .unwrap(),
            expected,
            "submitted message {submitted}"
        );
    }
    // Evidence with missing committed fields is malformed, not committed.
    assert!(matches!(
        connection
            .read_message_reply(&session, "submitted-malformed")
            .await,
        Err(AdapterError::Protocol(_))
    ));
    server.abort();
}

#[tokio::test]
async fn typed_wait_state_uses_normalized_pending_input() {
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
    assert!(state.active && state.running && state.queue_available);
    assert_eq!(state.pending_input, [WaitInput::Approval]);
    // Unknown normalized kinds stay visible as `Other`.
    assert_eq!(
        connection
            .read_wait_state(&NativeSessionId("wait-question".into()))
            .await
            .unwrap()
            .pending_input,
        [WaitInput::Question, WaitInput::Other]
    );
    for (id, reason, input) in [
        ("wait-idle", WaitReason::Idle, vec![]),
        (
            "wait-question",
            WaitReason::InputRequired,
            vec![WaitInput::Question, WaitInput::Other],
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

/// Normalized history pages pass `head_seq`, `next_cursor` and `has_more`
/// through untouched, and the native cut stays a positional parameter.
#[tokio::test]
async fn history_paging_passes_through_normalized_messages_and_cursors() {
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
    assert_eq!(first.messages[0].message_id, "original");
    assert_eq!(first.messages[0].role, "user");
    assert_eq!(first.messages[0].text, "fixture");
    assert_eq!(first.messages[0].blocks.len(), 1);
    assert_eq!(first.head_cursor, Some(HistoryCursor("seq:3".into())));
    assert_eq!(
        first.next_cursor,
        Some(HistoryCursor("opaque-fixture".into()))
    );
    let second = connection
        .read_history(&pages, first.next_cursor, 2)
        .await
        .unwrap();
    assert!(second.complete && second.next_cursor.is_none());
    assert!(second.messages.is_empty());

    // Forward paging keeps the caller's positional cursor opaque and pins the
    // native cut as `through_seq`.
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
    let cut = connection
        .read_history_at(
            &NativeSessionId("cut-history".into()),
            None,
            Some(HistoryCursor("seq:3".into())),
            2,
        )
        .await
        .unwrap();
    assert!(cut.complete);
    assert_eq!(cut.head_cursor, Some(HistoryCursor("seq:3".into())));

    // Attachment-bearing submissions keep their native encoding.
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
async fn content_parts_and_command_catalog_follow_capability_negotiation() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let attached = adapter.attach(&row).await.unwrap();
    assert!(
        attached
            .capabilities
            .contains(&whalerein_hub::OperationKind::ListComposerCommands),
        "a product that binds commands.list must advertise the operation"
    );
    let connection = attached.connection;
    let session = NativeSessionId("session".into());

    // The catalog is normalized into Hub entries, including the two kinds.
    let commands = connection.composer_commands(Some(&session)).await.unwrap();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].id, "command:compact");
    assert_eq!(commands[0].trigger_name, "compact");
    assert_eq!(
        commands[0].kind,
        whalerein_hub::ComposerCommandKind::Command
    );
    assert!(commands[0].instant);
    assert_eq!(commands[1].kind, whalerein_hub::ComposerCommandKind::Skill);
    assert!(!commands[1].instant);
    // A session-less catalog read forwards no session parameter.
    assert_eq!(connection.composer_commands(None).await.unwrap().len(), 2);

    // A malformed catalog fails closed instead of producing partial entries.
    for malformed in ["bad-catalog", "unknown-kind-catalog", "duplicate-catalog"] {
        assert!(
            matches!(
                connection
                    .composer_commands(Some(&NativeSessionId(malformed.into())))
                    .await,
                Err(AdapterError::Protocol(_))
            ),
            "malformed catalog {malformed} must be a protocol error"
        );
    }

    // `TurnInput::Content` maps text, images and both gated part types.
    let content = NativeCommand::Send {
        request_id: "content-parts".into(),
        session: session.clone(),
        input: TurnInput::Content {
            text: "summarize these".into(),
            images: Vec::new(),
            files: vec![StagedFile {
                path: "/fixture/staging/report.pdf".into(),
                media_type: "application/pdf".into(),
                name: "report.pdf".into(),
            }],
            remote_refs: vec![
                RemotePathRef {
                    path: "/fixture/src/main.rs".into(),
                    kind: RemotePathKind::File,
                },
                RemotePathRef {
                    path: "/fixture/docs".into(),
                    kind: RemotePathKind::Directory,
                },
            ],
            mode: DeliveryMode::EnqueueAfterRun,
        },
    };
    assert!(connection.execute(content).await.unwrap().is_confirmed());

    // Baseline image content keeps its existing encoding through Content.
    let with_image = NativeCommand::Send {
        request_id: "with-image".into(),
        session: session.clone(),
        input: TurnInput::Content {
            text: "fixture".into(),
            images: vec![InputImage {
                media_type: "image/png".into(),
                name: "fixture.png".into(),
                data: b"abc".to_vec(),
            }],
            files: Vec::new(),
            remote_refs: Vec::new(),
            mode: DeliveryMode::EnqueueAfterRun,
        },
    };
    assert!(connection.execute(with_image).await.unwrap().is_confirmed());
    server.abort();
}

#[tokio::test]
async fn gated_content_parts_fail_closed_without_the_product_capability() {
    let home = TestHome::new();
    // A product that proves the core surface but neither composer catalog nor
    // the additive content parts.
    let mut hello = home.hello(INCARNATION);
    hello["capabilities"] = json!(["session.list", "session.send"]);
    let server = home.serve_with_hello(hello);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let attached = adapter.attach(&row).await.unwrap();
    assert!(
        !attached
            .capabilities
            .contains(&whalerein_hub::OperationKind::ListComposerCommands),
        "an unadvertised commands.list must not become a capability"
    );
    let connection = attached.connection;
    let session = NativeSessionId("session".into());
    assert!(matches!(
        connection.composer_commands(Some(&session)).await,
        Err(AdapterError::Unsupported)
    ));

    let staged_only = NativeCommand::Send {
        request_id: "staged".into(),
        session: session.clone(),
        input: TurnInput::Content {
            text: "fixture".into(),
            images: Vec::new(),
            files: vec![StagedFile {
                path: "/fixture/staging/report.pdf".into(),
                media_type: "application/pdf".into(),
                name: "report.pdf".into(),
            }],
            remote_refs: Vec::new(),
            mode: DeliveryMode::EnqueueAfterRun,
        },
    };
    assert!(matches!(
        connection.execute(staged_only).await.unwrap(),
        ExecutionOutcome::Rejected {
            code: RejectCode::Unsupported,
            ..
        }
    ));
    let remote_only = NativeCommand::Send {
        request_id: "remote".into(),
        session,
        input: TurnInput::Content {
            text: "fixture".into(),
            images: Vec::new(),
            files: Vec::new(),
            remote_refs: vec![RemotePathRef {
                path: "/fixture/src/main.rs".into(),
                kind: RemotePathKind::File,
            }],
            mode: DeliveryMode::EnqueueAfterRun,
        },
    };
    assert!(matches!(
        connection.execute(remote_only).await.unwrap(),
        ExecutionOutcome::Rejected {
            code: RejectCode::Unsupported,
            ..
        }
    ));
    server.abort();
}

#[tokio::test]
async fn history_guards_fail_explicitly() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    // A normalized page above the requested message bound is a size failure.
    assert!(matches!(
        connection
            .read_history(&NativeSessionId("oversize-history".into()), None, 2)
            .await,
        Err(AdapterError::ResponseTooLarge)
    ));
    // A different projection means the page cannot be interpreted by this adapter.
    assert!(matches!(
        connection
            .read_history(
                &NativeSessionId("projection-mismatch-history".into()),
                None,
                2
            )
            .await,
        Err(AdapterError::Protocol(_))
    ));
    // `has_more` without a continuation is malformed.
    assert!(matches!(
        connection
            .read_history(&NativeSessionId("bad-history".into()), None, 2)
            .await,
        Err(AdapterError::Protocol(_))
    ));
    // A native NOT_FOUND stays a definite rejection.
    assert!(matches!(
        connection
            .read_history(&NativeSessionId("missing-history".into()), None, 2)
            .await,
        Err(AdapterError::Rejected(RejectCode::NotFound))
    ));
    server.abort();
}

#[tokio::test]
async fn session_state_reports_the_source_phase_and_rejects_inconsistent_shapes() {
    let home = TestHome::new();
    let server = home.serve(INCARNATION);
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    assert_eq!(
        connection
            .read_state(&NativeSessionId("session".into()))
            .await
            .unwrap()
            .phase,
        "running"
    );
    assert_eq!(
        connection
            .read_state(&NativeSessionId("cold-queue".into()))
            .await
            .unwrap()
            .phase,
        "inactive"
    );
    for session in ["invalid-phase", "inconsistent-state"] {
        assert!(
            matches!(
                connection
                    .read_state(&NativeSessionId(session.into()))
                    .await,
                Err(AdapterError::Protocol(_))
            ),
            "{session} must fail closed"
        );
    }
    // `model.read` fallback order and the `session.state` join are unchanged.
    let model = connection
        .read_state(&NativeSessionId("no-next-model".into()))
        .await
        .unwrap();
    assert_eq!(model.selected_model.as_deref(), Some("fixture/last-used"));
    server.abort();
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

/// `attachment.open` allocates one of the plugin's four connection-scoped
/// handles as soon as it succeeds. Any metadata the adapter rejects after the
/// open reply (invalid, expired, oversized, malformed or missing fields, or a
/// full local table) must hand the plugin handle back with `attachment.close`
/// instead of leaking it until its TTL.
#[tokio::test]
async fn open_attachment_releases_plugin_handles_when_post_open_metadata_is_rejected() {
    use std::collections::HashSet;
    use std::sync::{Arc as Shared, Mutex as Lock};

    const FAR_FUTURE: i64 = 9_999_999_999_999;
    let home = TestHome::new();
    let mut listener = home.listen(INCARNATION);
    let hello = home.hello(INCARNATION);
    let opens = Shared::new(Lock::new(Vec::<String>::new()));
    let closes = Shared::new(Lock::new(Vec::<(String, bool)>::new()));
    let active = Shared::new(Lock::new(HashSet::<String>::new()));
    let server_opens = Shared::clone(&opens);
    let server_closes = Shared::clone(&closes);
    let server_active = Shared::clone(&active);
    let server = tokio::spawn(async move {
        while let Some(socket) = listener.accept().await {
            let hello = hello.clone();
            let opens = Shared::clone(&server_opens);
            let closes = Shared::clone(&server_closes);
            let active = Shared::clone(&server_active);
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(socket);
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let method = request["method"].as_str().unwrap();
                    let params = &request["params"];
                    let result = match method {
                        "initialize" => hello.clone(),
                        "ping" => json!({"ok": true, "incarnation_id": INCARNATION}),
                        "attachment.open" => {
                            let name = params["attachment_ref"]["name"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            let metadata =
                                |handle: &str, max_chunk_bytes: Value, expires_at_unix_ms: i64| {
                                    json!({
                                        "handle": handle,
                                        "media_type": "application/octet-stream",
                                        "name": name,
                                        "size": 5,
                                        "max_chunk_bytes": max_chunk_bytes,
                                        "expires_at_unix_ms": expires_at_unix_ms,
                                    })
                                };
                            let response = match name.as_str() {
                                "expired" => metadata("h-expired", json!(3), 1),
                                "zero-chunk" => metadata("h-zero", json!(0), FAR_FUTURE),
                                // Malformed plugin payload: the handle is still
                                // present and must be released by the adapter.
                                "missing-fields" => json!({"handle": "h-missing"}),
                                "bad-chunk-type" => {
                                    metadata("h-bad-type", json!("many"), FAR_FUTURE)
                                }
                                // No usable handle exists to close.
                                "empty-handle" => metadata("", json!(3), FAR_FUTURE),
                                "missing-handle" => {
                                    let mut value = metadata("placeholder", json!(3), FAR_FUTURE);
                                    value.as_object_mut().unwrap().remove("handle");
                                    value
                                }
                                other if other.starts_with("valid-") => {
                                    metadata(&format!("h-{other}"), json!(3), FAR_FUTURE)
                                }
                                other => panic!("unexpected attachment fixture {other}"),
                            };
                            if let Some(handle) = response["handle"].as_str() {
                                if !handle.is_empty() {
                                    opens.lock().unwrap().push(handle.to_owned());
                                    active.lock().unwrap().insert(handle.to_owned());
                                }
                            }
                            response
                        }
                        "attachment.close" => {
                            let handle = params["handle"].as_str().unwrap_or_default().to_owned();
                            let cancel = params["cancel"].as_bool().unwrap_or(false);
                            active.lock().unwrap().remove(&handle);
                            closes.lock().unwrap().push((handle, cancel));
                            json!({"ok": true})
                        }
                        other => panic!("unexpected attachment fixture method {other}"),
                    };
                    send(
                        &mut writer,
                        json!({"jsonrpc": "2.0", "id": request["id"], "result": result}),
                    )
                    .await;
                }
            });
        }
    });
    let adapter = home.adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let connection = adapter.attach(&row).await.unwrap().connection;
    let session = NativeSessionId("session".into());
    let reference = |name: &str| NativeAttachmentRef {
        attachment_id: "sha256:fixture".into(),
        media_type: "application/octet-stream".into(),
        width: None,
        height: None,
        bytes: Some(5),
        name: Some(name.into()),
    };
    let closed = |handle: &str| -> Vec<(String, bool)> {
        closes
            .lock()
            .unwrap()
            .iter()
            .filter(|(closed, _)| closed == handle)
            .cloned()
            .collect()
    };

    for (name, handle) in [
        ("expired", "h-expired"),
        ("zero-chunk", "h-zero"),
        ("missing-fields", "h-missing"),
        ("bad-chunk-type", "h-bad-type"),
    ] {
        assert!(
            matches!(
                connection.open_attachment(&session, &reference(name)).await,
                Err(AdapterError::Protocol(_))
            ),
            "{name} metadata must be rejected"
        );
        let released = closed(handle);
        assert_eq!(
            released.len(),
            1,
            "{name}: the just-opened handle {handle} must be closed exactly once (opens: {opens:?}, closes: {closes:?})",
            opens = opens.lock().unwrap(),
            closes = closes.lock().unwrap(),
        );
        assert!(released[0].1, "{name}: cleanup close must cancel the read");
        assert!(
            active.lock().unwrap().is_empty(),
            "{name}: the plugin handle table must not retain a rejected attachment"
        );
    }

    // Without a usable handle in the reply there is nothing the adapter can
    // name in `attachment.close`; it must still reject the malformed result.
    for name in ["empty-handle", "missing-handle"] {
        assert!(
            matches!(
                connection.open_attachment(&session, &reference(name)).await,
                Err(AdapterError::Protocol(_))
            ),
            "{name} result must be rejected"
        );
    }
    assert!(active.lock().unwrap().is_empty());
    assert!(
        closes
            .lock()
            .unwrap()
            .iter()
            .all(|(handle, _)| !handle.is_empty()),
        "the adapter must not send attachment.close without a handle"
    );

    // A successful open hands the handle to the caller and is not closed early.
    let mut opened = Vec::new();
    for index in 0..64 {
        let name = format!("valid-{index}");
        let attachment = connection
            .open_attachment(&session, &reference(&name))
            .await
            .unwrap();
        let handle = format!("h-{name}");
        assert_eq!(attachment.native_handle, handle);
        assert!(
            closed(&handle).is_empty(),
            "a handle handed to the caller must stay open until it is closed"
        );
        opened.push(handle);
        assert_eq!(active.lock().unwrap().len(), index + 1);
    }

    // A 65th open exceeds the adapter's local table: the newly opened plugin
    // handle must be returned, leaving the 64 accepted handles untouched.
    assert!(
        matches!(
            connection
                .open_attachment(&session, &reference("valid-64"))
                .await,
            Err(AdapterError::Protocol(_))
        ),
        "a handle beyond the local table cap must be rejected"
    );
    let rejected = closed("h-valid-64");
    assert_eq!(
        rejected.len(),
        1,
        "the over-cap handle must be closed exactly once"
    );
    assert!(rejected[0].1, "over-cap cleanup must cancel the read");
    assert_eq!(active.lock().unwrap().len(), 64);
    assert!(!active.lock().unwrap().contains("h-valid-64"));

    for handle in &opened {
        connection.close_attachment(handle, false).await.unwrap();
        assert_eq!(closed(handle).len(), 1);
    }
    assert!(
        active.lock().unwrap().is_empty(),
        "every plugin handle must be released"
    );
    server.abort();
}

#[tokio::test]
async fn offline_profile_setup_reports_missing_incompatible_and_unreadable_packages() {
    let home = TestHome::new();
    std::fs::remove_file(home.profile.join("run/profile-id")).unwrap();
    let spec = test_spec();
    let adapter = home.installer_adapter();
    assert!(!adapter.keep_unavailable_candidates());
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
        .join(spec.plugin_package)
        .join("package.json");
    std::fs::write(
        &manifest,
        format!(
            r#"{{"name":"{}","version":"2.0.0","{}":2}}"#,
            spec.plugin_package, spec.plugin_protocol_key
        ),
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
    let missing_bin = home.config().with_product_bin("/fixture/product-not-found");
    let unavailable = AppServerAdapter::with_runtime(missing_bin, Some(home.run.clone())).unwrap();
    assert!(matches!(
        unavailable.install_plugin("work").await,
        crate::InstallOutcome::Failed { .. }
    ));
}

#[tokio::test]
async fn adapter_health_and_attach_fail_closed_on_identity_and_capability_drift() {
    let home = TestHome::new();
    home.package_installed();
    // A missing `ready_capability` is unhealthy even when the process answers,
    // and the candidate is not attachable.
    let mut hello = home.hello(INCARNATION);
    hello["capabilities"] = json!(["session.state"]);
    let server = home.serve_with_hello(hello);
    let adapter = home.adapter();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].install, whalerein_hub::InstallState::Unsupported);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Unhealthy);
    assert!(!health.repairable);
    assert!(adapter.attach(&rows[0]).await.is_err());
    // Health needs a locator; a locator-less candidate has none.
    let mut anonymous = rows[0].clone();
    anonymous.locator = None;
    assert!(adapter.app_server_health(&anonymous).await.is_none());
    server.abort();

    // A discovered endpoint outside the configured home scope is refused.
    let server = home.serve(SECOND);
    let scoped = home.adapter();
    let row = scoped.discover().await.unwrap().remove(0);
    let other_home = home.base.join("other-home");
    std::fs::create_dir_all(&other_home).unwrap();
    let outside = AppServerAdapter::with_runtime(
        home.config().with_product_home(&other_home),
        Some(home.run.clone()),
    )
    .unwrap();
    assert!(matches!(
        outside.attach(&row).await,
        Err(AdapterError::AttachmentRejected(_))
    ));
    assert!(matches!(
        AppServerAdapter::new(home.config()),
        Ok(adapter) if adapter.spec().product == test_spec().product
    ));
    server.abort();
}

#[tokio::test]
async fn an_installed_manifest_without_files_is_unhealthy_and_repairable() {
    let home = TestHome::new();
    // A profile that only declares the dependency still proves a stale install.
    std::fs::write(
        home.profile.join("package.json"),
        format!(
            r#"{{"dependencies":{{"{}":"9.8.7"}}}}"#,
            test_spec().plugin_package
        ),
    )
    .unwrap();
    let adapter = home.installer_adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    assert_eq!(row.install, whalerein_hub::InstallState::Installed);
    let health = adapter.app_server_health(&row).await.unwrap();
    assert_eq!(health.state, AppServerState::Unhealthy);
    assert!(health.repairable);
    assert!(health.installed_version.is_none());
    assert!(adapter.apply_bundled_app_server(&row).await.unwrap());
}

/// A stale installed package version (same wire protocol, older files) must
/// report `Update` and be replaced by the bundled package.
#[tokio::test]
async fn stale_installed_plugin_version_reports_update_and_reinstalls() {
    let home = TestHome::new();
    let adapter = home.installer_adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    assert_eq!(
        adapter.app_server_health(&row).await.unwrap().state,
        AppServerState::Missing
    );
    home.package_installed();
    let manifest = home
        .profile
        .join("node_modules")
        .join(test_spec().plugin_package)
        .join("package.json");
    std::fs::write(
        &manifest,
        format!(
            r#"{{"name":"{}","version":"0.0.1","{}":1}}"#,
            test_spec().plugin_package,
            test_spec().plugin_protocol_key
        ),
    )
    .unwrap();
    let health = adapter.app_server_health(&row).await.unwrap();
    assert_eq!(health.state, AppServerState::Update);
    assert!(health.repairable);
    assert_eq!(health.installed_version.as_deref(), Some("0.0.1"));
    assert_eq!(health.bundled_version, "9.8.7");
    assert!(adapter.apply_bundled_app_server(&row).await.unwrap());
    assert!(std::fs::read_to_string(&manifest)
        .unwrap()
        .contains("\"version\":\"9.8.7\""));
    assert_eq!(
        adapter.app_server_health(&row).await.unwrap().state,
        AppServerState::Restart
    );
}

#[tokio::test]
async fn install_stages_the_bundled_kit_dependency_for_a_cached_bundle() {
    let home = TestHome::new();
    let adapter = home.installer_adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    assert!(adapter.apply_bundled_app_server(&row).await.unwrap());
    let staged = home
        .profile
        .join("node_modules")
        .join(test_spec().plugin_package)
        .join("node_modules")
        .join(TEST_KIT_PACKAGE);
    assert_eq!(
        std::fs::read_to_string(staged.join("index.js")).unwrap(),
        "export {};"
    );
    assert!(staged.join("package.json").is_file());
    // Nested module directories survive, unrelated files are not copied.
    assert!(staged.join("src/nested/deep.js").is_file());
    assert!(!staged.join("src/ignored.txt").exists());
}

#[tokio::test]
async fn install_stages_the_kit_from_the_dev_checkout_layout() {
    let home = TestHome::new();
    // Only the repo/dev sibling layout remains.
    std::fs::remove_dir_all(home.bundle.join("node_modules")).unwrap();
    assert!(home.base.join("test-kit").is_dir());
    let adapter = home.installer_adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    assert!(adapter.apply_bundled_app_server(&row).await.unwrap());
    let staged = home
        .profile
        .join("node_modules")
        .join(test_spec().plugin_package)
        .join("node_modules")
        .join(TEST_KIT_PACKAGE);
    assert!(staged.join("package.json").is_file());
    assert!(staged.join("src/nested/deep.js").is_file());
}

#[tokio::test]
async fn install_reports_a_missing_bundle_dependency() {
    let home = TestHome::new();
    std::fs::remove_dir_all(home.bundle.join("node_modules")).unwrap();
    std::fs::remove_dir_all(home.base.join("test-kit")).unwrap();
    let adapter = home.installer_adapter();
    let row = adapter.discover().await.unwrap().remove(0);
    let outcome = adapter.install_candidate_plugin(&row).await;
    assert!(
        matches!(
            &outcome,
            crate::InstallOutcome::Failed { detail } if detail.contains(TEST_KIT_PACKAGE)
        ),
        "missing dependency must fail clearly, got {outcome:?}"
    );
}

#[tokio::test]
async fn an_uncached_install_leaves_the_bundle_untouched() {
    let home = TestHome::new();
    std::fs::remove_dir_all(home.bundle.join("node_modules")).unwrap();
    let mut config = home.config();
    config.bundle_cache = None;
    let adapter = AppServerAdapter::with_runtime(
        config.with_product_bin(home.installer_script().to_str().unwrap()),
        Some(home.run.clone()),
    )
    .unwrap();
    let row = adapter.discover().await.unwrap().remove(0);
    // The repo layout resolves the kit through the checkout, so no staging is
    // needed and nothing is written into the source bundle.
    assert!(matches!(
        adapter.apply_bundled_app_server(&row).await,
        Ok(true)
    ));
    assert!(!home.bundle.join("node_modules").exists());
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
        "protocol_version": 1, "server_version": "9.8.7",
        "product": test_spec().product, "display_name": test_spec().display_name,
        "projection": test_spec().projection,
        "profile": "work", "profile_id": PROFILE_ID, "profile_dir": home.profile,
        "home_dir": home.home, "incarnation_id": INCARNATION,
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
                        send_notification(
                            &mut writer,
                            "approval.changed",
                            json!({"subscription_id": "sub-all", "kind": "asked", "approval": other}),
                        )
                        .await;
                        let mut mine = approval();
                        mine["approval_id"] = json!("approval-0");
                        mine["session_id"] = json!("session-0");
                        send_notification(
                            &mut writer,
                            "approval.changed",
                            json!({"subscription_id": "sub-all", "kind": "resolved", "approval": mine}),
                        )
                        .await;
                    } else if method == "session.watch_activity" {
                        for payload in [
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "turn_started"}),
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "questions_changed"}),
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "turn_ended", "committed": true}),
                            json!({"watch_id": "act-1", "session_id": "session-19", "kind": "turn_ended", "committed": false}),
                        ] {
                            send_notification(&mut writer, "session.activity", payload).await;
                        }
                        let mut asked = approval();
                        asked["session_id"] = json!("session-19");
                        send_notification(
                            &mut writer,
                            "approval.changed",
                            json!({"subscription_id": "sub-all", "kind": "asked", "approval": asked}),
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

    // Open 20 concurrent watches (> App Server's 16-subscription cap) and verify only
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

// ---------------------------------------------------------------------------
// Single-file (file-copy) install strategy
// ---------------------------------------------------------------------------

fn file_plugin_source(version: &str) -> String {
    format!(
        "// test-plugin version={version} protocol=1 product=filetest\n\
         export default async function () {{ return {{}} }}\n"
    )
}

struct FileHome {
    _temp: tempfile::TempDir,
    base: PathBuf,
    home: PathBuf,
    run: PathBuf,
    bundle: PathBuf,
}

impl FileHome {
    fn new() -> Self {
        #[cfg(unix)]
        let temp = tempfile::Builder::new()
            .prefix("wr-filecopy-")
            .tempdir_in("/tmp")
            .unwrap();
        #[cfg(not(unix))]
        let temp = tempfile::Builder::new()
            .prefix("wr-filecopy-")
            .tempdir()
            .unwrap();
        let base = crate::paths::canonical_profile_path(temp.path()).unwrap();
        let run = base.join("run");
        std::fs::create_dir(&run).unwrap();
        #[cfg(unix)]
        permissions(&run, 0o700);
        let home = base.join("config").join("filetest");
        let bundle = base.join("bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(
            bundle.join(FILE_INSTALL.bundle_relative_file),
            file_plugin_source(file_bundle_version()),
        )
        .unwrap();
        Self {
            _temp: temp,
            base,
            home,
            run,
            bundle,
        }
    }

    fn config(&self) -> AppServerConfig {
        AppServerConfig::new(file_spec(), self.bundle.clone()).with_product_home(&self.home)
    }

    fn adapter(&self) -> AppServerAdapter {
        AppServerAdapter::with_runtime(self.config(), Some(self.run.clone())).unwrap()
    }

    fn installed(&self) -> PathBuf {
        self.home.join(FILE_INSTALL.install_relative_path)
    }

    fn write_install(&self, version: &str) {
        let path = self.installed();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, file_plugin_source(version)).unwrap();
    }

    fn write_raw_install(&self, contents: &str) {
        let path = self.installed();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
}

#[tokio::test]
async fn file_copy_install_and_setup_row_track_every_install_state() {
    let home = FileHome::new();
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let adapter = home.adapter();

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.product, "filetest");
    assert_eq!(row.profile, "file");
    assert_eq!(row.label, "FileTest");
    assert_eq!(row.display_hint, "FileTest");
    assert_eq!(row.agent_key, "");
    assert_eq!(row.registration_key, "filetest-setup");
    assert!(!row.live);
    assert!(row.instance_id.is_none());
    assert_eq!(row.endpoint.descriptor, "");
    assert!(!row.endpoint.fingerprint.is_empty());
    assert_eq!(row.locator.as_deref(), home.home.to_str());
    assert_eq!(row.install, InstallState::InstalledWithoutPlugin);
    // Setup rows stay visible; package-manager adapters keep hiding
    // unavailable candidates.
    assert!(adapter.keep_unavailable_candidates());
    // A setup row has no attachment proof and can never be attached.
    assert!(adapter.attach(row).await.is_err());

    let health = adapter.app_server_health(row).await.unwrap();
    assert_eq!(health.state, AppServerState::Missing);
    assert!(health.repairable);
    assert!(health.installed_version.is_none());
    assert!(health.running_version.is_none());
    assert_eq!(health.bundled_version, "7.6.5");
    assert!(health.detail.as_deref().unwrap().contains("FileTest"));

    assert_eq!(
        adapter.install_candidate_plugin(row).await,
        crate::InstallOutcome::Installed {
            restart_required: true
        }
    );
    assert!(home.installed().is_file());
    #[cfg(unix)]
    {
        assert_eq!(
            std::fs::metadata(home.installed())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            std::fs::metadata(home.installed().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    // No staging files are left behind by the atomic write.
    let left_over: Vec<_> = std::fs::read_dir(home.installed().parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(left_over.len(), 1);

    assert_eq!(
        adapter.install_candidate_plugin(row).await,
        crate::InstallOutcome::AlreadyInstalled
    );
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows[0].install, InstallState::Installed);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Restart);
    assert_eq!(health.installed_version.as_deref(), Some("7.6.5"));
    assert!(health.detail.as_deref().unwrap().contains("FileTest"));
    assert!(!health.repairable);

    // A stale installed version reports Update and a repair reinstalls it.
    home.write_install("6.0.0");
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows[0].install, InstallState::InstalledWithoutPlugin);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Update);
    assert!(health.repairable);
    assert_eq!(health.installed_version.as_deref(), Some("6.0.0"));
    assert!(health.detail.as_deref().unwrap().contains("7.6.5"));
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.unwrap());
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Restart);
    assert_eq!(health.installed_version.as_deref(), Some("7.6.5"));
    // A current install needs no setup action.
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.is_err());

    // A malformed marker means the file exists but is stale.
    home.write_raw_install("// test-plugin protocol=1\nexport {}\n");
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Update);
    assert!(health.installed_version.is_none());
    home.write_raw_install("not a marker at all\n");
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Update);
    assert!(health.installed_version.is_none());

    // Uninstall removes exactly the plugin file and is idempotent.
    adapter.uninstall_plugin("file").await.unwrap();
    assert!(!home.installed().exists());
    adapter.uninstall_plugin("file").await.unwrap();
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Missing);
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.unwrap());

    // A failed install names the missing bundled file.
    std::fs::remove_file(home.bundle.join(FILE_INSTALL.bundle_relative_file)).unwrap();
    let rows = adapter.discover().await.unwrap();
    assert!(matches!(
        adapter.install_candidate_plugin(&rows[0]).await,
        crate::InstallOutcome::Failed { detail } if detail.contains("missing")
    ));
}

#[tokio::test]
async fn file_copy_platform_and_binary_gates_report_unsupported() {
    let home = FileHome::new();
    let adapter = home.adapter();

    // Binary missing: the plugin can be copied but nothing can run it.
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(false));
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].install, InstallState::NotInstalled);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Unsupported);
    assert!(!health.repairable);
    assert!(health.detail.as_deref().unwrap().contains("not installed"));
    assert!(matches!(
        adapter.install_candidate_plugin(&rows[0]).await,
        crate::InstallOutcome::Unsupported { .. }
    ));
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.is_err());

    // Platform gate: nothing to install and nothing to discover.
    FILE_PLATFORM.with(|cell| cell.set(false));
    FILE_BINARY.with(|cell| cell.set(true));
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].install, InstallState::Unsupported);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Unsupported);
    assert!(health
        .detail
        .as_deref()
        .unwrap()
        .contains("not supported on this platform"));
    assert_eq!(
        adapter.install_candidate_plugin(&rows[0]).await,
        crate::InstallOutcome::Unsupported {
            detail: "FileTest is not supported on this platform.".into()
        }
    );
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.is_err());
    // Uninstall stays available even behind the platform gate.
    adapter.uninstall_plugin("file").await.unwrap();
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
}

#[tokio::test]
async fn file_copy_install_hardens_its_directory_and_preserves_existing_modes() {
    let home = FileHome::new();
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    // An existing product home keeps its own mode; only new directories are
    // created 0700.
    std::fs::create_dir_all(&home.home).unwrap();
    #[cfg(unix)]
    permissions(&home.home, 0o755);
    let adapter = home.adapter();
    let rows = adapter.discover().await.unwrap();
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.unwrap());
    #[cfg(unix)]
    {
        assert_eq!(
            std::fs::metadata(&home.home).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(home.installed().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    // An in-place overwrite swaps the file atomically; the installed marker
    // then disagrees with the bundled version and health reports Update again.
    std::fs::write(
        home.bundle.join(FILE_INSTALL.bundle_relative_file),
        file_plugin_source("9.9.9"),
    )
    .unwrap();
    assert_eq!(
        adapter.install_candidate_plugin(&rows[0]).await,
        crate::InstallOutcome::Installed {
            restart_required: true
        }
    );
    assert!(std::fs::read_to_string(home.installed())
        .unwrap()
        .contains("version=9.9.9"));
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Update);
    assert!(health.repairable);
    // Restoring the bundled artifact and repairing converges on the bundle.
    std::fs::write(
        home.bundle.join(FILE_INSTALL.bundle_relative_file),
        file_plugin_source(file_bundle_version()),
    )
    .unwrap();
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.unwrap());
    assert!(std::fs::read_to_string(home.installed())
        .unwrap()
        .contains("version=7.6.5"));
}

#[tokio::test]
async fn file_copy_candidates_outside_the_adapter_home_are_rejected() {
    let home = FileHome::new();
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let adapter = home.adapter();
    let mut row = adapter.discover().await.unwrap().remove(0);

    row.locator = Some("/fixture/other-home".into());
    assert_eq!(
        adapter.install_candidate_plugin(&row).await,
        crate::InstallOutcome::Failed {
            detail: "The FileTest profile is unavailable.".into()
        }
    );
    assert_eq!(
        adapter.apply_bundled_app_server(&row).await,
        Err("The FileTest profile is unavailable.".to_string())
    );
    assert!(adapter.app_server_health(&row).await.is_none());

    row.locator = None;
    assert_eq!(
        adapter.install_candidate_plugin(&row).await,
        crate::InstallOutcome::Failed {
            detail: "The FileTest profile is unavailable.".into()
        }
    );
    assert!(adapter.app_server_health(&row).await.is_none());

    // Wrong product or invalid profile name is rejected before any filesystem
    // access.
    let mut row = adapter.discover().await.unwrap().remove(0);
    row.product = "other".into();
    assert!(matches!(
        adapter.install_candidate_plugin(&row).await,
        crate::InstallOutcome::Failed { .. }
    ));
    row.product = "filetest".into();
    row.profile = "../escape".into();
    assert!(matches!(
        adapter.install_candidate_plugin(&row).await,
        crate::InstallOutcome::Failed { .. }
    ));
    assert_eq!(
        adapter.install_plugin("../escape").await,
        crate::InstallOutcome::Unsupported {
            detail: "Invalid FileTest profile name.".into()
        }
    );
}

#[test]
fn version_marker_parser_rejects_malformed_markers() {
    let parse =
        |contents: &str| crate::installer::parse_version_marker(contents, "// test-plugin ");
    assert_eq!(
        parse("// test-plugin version=1.2.3 protocol=1\nbody"),
        Some("1.2.3".into())
    );
    assert_eq!(
        parse("// test-plugin protocol=1 version=0.0.0-pre.1\n"),
        Some("0.0.0-pre.1".into())
    );
    assert_eq!(parse("// test-plugin version=1.2.3"), Some("1.2.3".into()));
    for contents in [
        "",
        "// test-plugin protocol=1\n",
        "// test-plugin version=\n",
        "// test-plugin version=v1.2.3\n",
        "// test-pluginx version=1.2.3\n",
        "\n// test-plugin version=1.2.3",
    ] {
        assert_eq!(parse(contents), None, "{contents:?}");
    }
    assert_eq!(
        crate::installer::parse_version_marker("// marker version=1.2.3", ""),
        None
    );
    let home = FileHome::new();
    assert_eq!(
        crate::installer::installed_file_plugin(file_spec(), &home.home),
        None
    );
    home.write_install("3.2.1");
    assert_eq!(
        crate::installer::installed_file_plugin(file_spec(), &home.home),
        Some(crate::InstalledFilePlugin {
            version: Some("3.2.1".into())
        })
    );
    assert_eq!(
        crate::installer::installed_file_plugin(test_spec(), &home.home),
        None
    );
    assert_eq!(
        crate::installer::file_install_path(file_spec(), &home.home),
        Some(home.installed())
    );
    assert_eq!(
        crate::installer::file_install_path(test_spec(), &home.home),
        None
    );
}

#[tokio::test]
async fn file_copy_setup_row_requires_the_hook_home_to_match_the_adapter_home() {
    // The hook and the adapter resolve the same default home in production; an
    // environment change between construction and discovery suppresses setup.
    let home = FileHome::new();
    let default_home = home.base.join("default-home");
    std::fs::create_dir_all(&default_home).unwrap();
    let _lock = FILE_ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let saved = std::env::var_os("TEST_FILE_COPY_HOME");
    std::env::set_var("TEST_FILE_COPY_HOME", &default_home);
    let config = AppServerConfig::new(file_spec(), home.bundle.clone());
    let adapter = AppServerAdapter::with_runtime(config, Some(home.run.clone())).unwrap();
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].locator.as_deref(), default_home.to_str());

    let other = home.base.join("other-home");
    std::fs::create_dir_all(&other).unwrap();
    std::env::set_var("TEST_FILE_COPY_HOME", &other);
    let rows = adapter.discover().await.unwrap();
    assert!(rows.is_empty());
    match saved {
        Some(value) => std::env::set_var("TEST_FILE_COPY_HOME", value),
        None => std::env::remove_var("TEST_FILE_COPY_HOME"),
    }
}

#[cfg(unix)]
fn file_hello(
    home: &Path,
    profile_dir: &Path,
    incarnation: &str,
    server_version: &str,
    capabilities: &[&str],
) -> Value {
    json!({
        "protocol_version": 1,
        "server_version": server_version,
        "product": file_spec().product,
        "display_name": file_spec().display_name,
        "projection": file_spec().projection,
        "profile": "file",
        "profile_id": FILE_PROFILE_ID,
        "profile_dir": profile_dir,
        "home_dir": home,
        "incarnation_id": incarnation,
        "product_version": "1.19.6",
        "capabilities": capabilities,
        "features": {
            "live_text": true, "live_reasoning": true, "tool_activity": true,
            "conversation_notices": true, "attachments": false
        }
    })
}

#[cfg(unix)]
fn file_listener(home: &FileHome, id: &str) -> (PathBuf, UnixListener) {
    let path = home.run.join(format!("{id}.sock"));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    permissions(&path, 0o600);
    (path, listener)
}

#[cfg(unix)]
#[tokio::test]
async fn file_copy_live_health_covers_ready_update_restart_and_unhealthy() {
    let home = FileHome::new();
    home.write_install(file_bundle_version());
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let work = home.base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = crate::paths::canonical_profile_path(&work).unwrap();
    let canonical_home = crate::paths::canonical_profile_path(&home.home).unwrap();
    let adapter = home.adapter();

    // Current plugin, current handshake -> Ready.
    let (path, listener) = file_listener(&home, "12345678-55555555");
    let hello = file_hello(
        &canonical_home,
        &work,
        "55555555555555555555555555555555",
        file_bundle_version(),
        &["session.list", "session.create"],
    );
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_client(socket, hello.clone()));
        }
    });
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1, "no setup row while an instance is live");
    assert!(rows[0].live);
    assert_eq!(rows[0].agent_key, FILE_PROFILE_ID);
    assert_eq!(rows[0].install, InstallState::Installed);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Ready);
    assert_eq!(health.running_version.as_deref(), Some("7.6.5"));
    assert_eq!(health.installed_version.as_deref(), Some("7.6.5"));

    // A stale installed file while the process keeps running -> Update.
    home.write_install("1.0.0");
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Update);
    assert!(health.repairable);
    assert_eq!(health.installed_version.as_deref(), Some("1.0.0"));

    // Installed current but a live process still runs the old plugin ->
    // Restart.
    server.abort();
    let _ = std::fs::remove_file(&path);
    home.write_install(file_bundle_version());
    let (path, listener) = file_listener(&home, "12345678-55555555");
    let stale = file_hello(
        &canonical_home,
        &work,
        "55555555555555555555555555555555",
        "0.0.1",
        &["session.list"],
    );
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_client(socket, stale.clone()));
        }
    });
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Restart);
    assert!(health.detail.as_deref().unwrap().contains("FileTest"));

    // A live process that cannot serve inventory -> Unhealthy and not
    // attachable.
    server.abort();
    let _ = std::fs::remove_file(&path);
    let (path, listener) = file_listener(&home, "12345678-55555555");
    let unhealthy = file_hello(
        &canonical_home,
        &work,
        "55555555555555555555555555555555",
        file_bundle_version(),
        &["session.state"],
    );
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_client(socket, unhealthy.clone()));
        }
    });
    let rows = adapter.discover().await.unwrap();
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Unhealthy);
    assert!(!health.repairable);
    assert!(adapter.attach(&rows[0]).await.is_err());
    server.abort();
    let _ = std::fs::remove_file(&path);
}

// ---------------------------------------------------------------------------
// Plugin-manager command deadline and cancellation
// ---------------------------------------------------------------------------

/// Script that hangs on its first invocation (marking `<marker>`), leaving a
/// shell plus a background `sleep` child holding the stdout/stderr pipes, and
/// exits successfully on every later invocation. The pid files let the test
/// prove both processes were terminated instead of orphaned.
#[cfg(unix)]
fn plugin_hang_script(home: &TestHome, marker: &Path, pidfile: &Path, childfile: &Path) -> PathBuf {
    home.plugin_script(
        &format!(
            "#!/bin/sh\nset -eu\nif [ ! -f '{marker}' ]; then\n  : > '{marker}'\n  echo $$ > '{pidfile}'\n  sleep 12 &\n  echo $! > '{childfile}'\n  wait\nfi\nexit 0\n",
            marker = marker.display(),
            pidfile = pidfile.display(),
            childfile = childfile.display(),
        ),
        "@echo off\r\nexit /b 0\r\n",
    )
}

#[cfg(unix)]
fn test_pid_alive(pid: i32) -> bool {
    rustix::process::Pid::from_raw(pid)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

/// Best-effort cleanup so a red assertion never leaks `sleep 60` children.
#[cfg(unix)]
struct HangPids {
    pidfiles: Vec<PathBuf>,
    seen: Vec<i32>,
}

#[cfg(unix)]
impl HangPids {
    fn new(pidfiles: Vec<PathBuf>) -> Self {
        Self {
            pidfiles,
            seen: Vec::new(),
        }
    }

    async fn collect(&mut self, expected: usize) -> Vec<i32> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let pids: Vec<i32> = self
                .pidfiles
                .iter()
                .filter_map(|path| std::fs::read_to_string(path).ok())
                .filter_map(|text| text.trim().parse::<i32>().ok())
                .collect();
            if pids.len() >= expected {
                for pid in &pids {
                    if !self.seen.contains(pid) {
                        self.seen.push(*pid);
                    }
                }
                return pids;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the hanging fixture never recorded its pids: {pids:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn expect_dead(&self, pids: &[i32]) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let alive: Vec<i32> = pids
                .iter()
                .copied()
                .filter(|pid| test_pid_alive(*pid))
                .collect();
            if alive.is_empty() {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("plugin-manager child processes were not terminated: {alive:?}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[cfg(unix)]
impl Drop for HangPids {
    fn drop(&mut self) {
        for pid in &self.seen {
            if let Some(pid) = rustix::process::Pid::from_raw(*pid) {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

/// A hung plugin-manager command (here a fake `product_bin` that sleeps while
/// holding its pipes) must fail within the configured deadline, terminate the
/// whole child process group, and release the installation lock so the next
/// operation is not rejected as "in progress".
#[cfg(unix)]
#[tokio::test]
async fn hanging_plugin_manager_command_times_out_kills_child_and_releases_install_lock() {
    use crate::InstallOutcome;
    use std::time::Instant;

    let home = TestHome::new();
    let marker = home.home.join("hung-once");
    let pidfile = home.home.join("hung-shell.pid");
    let childfile = home.home.join("hung-child.pid");
    let script = plugin_hang_script(&home, &marker, &pidfile, &childfile);
    let mut pids = HangPids::new(vec![pidfile.clone(), childfile.clone()]);
    let config = home
        .config()
        .with_product_bin(script.to_str().unwrap())
        .with_command_timeout(Duration::from_secs(1));
    let adapter = AppServerAdapter::with_runtime(config, Some(home.run.clone())).unwrap();

    let started = Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(3), adapter.install_plugin("work"))
        .await
        .expect("install_plugin must return a bounded failure instead of hanging");
    let elapsed = started.elapsed();
    match outcome {
        InstallOutcome::Failed { detail } => {
            assert!(
                detail.contains("timed out"),
                "timeout failure should name the deadline: {detail}"
            );
        }
        other => panic!("expected a timed-out Failed outcome, got {other:?}"),
    }
    assert!(
        elapsed < Duration::from_secs(3),
        "hung plugin command must fail near the deadline, took {elapsed:?}"
    );

    let recorded = pids.collect(2).await;
    pids.expect_dead(&recorded).await;

    // The lock guard must be released once the timed-out install returns: a
    // second operation takes the lock and runs (the script's second invocation
    // exits immediately) instead of waiting forever or reporting "in progress".
    let second = tokio::time::timeout(Duration::from_secs(1), adapter.uninstall_plugin("work"))
        .await
        .expect("a second plugin operation must not be blocked by a released install lock");
    assert!(
        second.is_ok(),
        "second plugin operation after a timed-out install failed: {second:?}"
    );
}

/// Dropping/cancelling the install future (for example a cancelled Settings
/// command) must terminate the plugin-manager child and its descendants and
/// release the installation lock instead of leaving an orphan mutating the
/// profile.
#[cfg(unix)]
#[tokio::test]
async fn cancelled_install_terminates_plugin_manager_child_and_releases_lock() {
    let home = TestHome::new();
    let marker = home.home.join("hung-once");
    let pidfile = home.home.join("hung-shell.pid");
    let childfile = home.home.join("hung-child.pid");
    let script = plugin_hang_script(&home, &marker, &pidfile, &childfile);
    let mut pids = HangPids::new(vec![pidfile.clone(), childfile.clone()]);
    let config = home
        .config()
        .with_product_bin(script.to_str().unwrap())
        .with_command_timeout(Duration::from_secs(120));
    let adapter = Arc::new(AppServerAdapter::with_runtime(config, Some(home.run.clone())).unwrap());

    let task_adapter = Arc::clone(&adapter);
    let task = tokio::spawn(async move { task_adapter.install_plugin("work").await });
    let recorded = pids.collect(2).await;
    // The command is now running (shell + sleep child). Cancel the caller.
    task.abort();
    let joined = task.await;
    assert!(joined.is_err(), "the install task was cancelled");

    pids.expect_dead(&recorded).await;

    let second = tokio::time::timeout(Duration::from_secs(1), adapter.uninstall_plugin("work"))
        .await
        .expect("cancelling an install must release the install lock");
    assert!(
        second.is_ok(),
        "plugin operation after cancellation failed: {second:?}"
    );
}

#[tokio::test]
async fn prepare_bundle_strips_staged_dependencies_and_offline_command_falls_back_only_on_cache_miss(
) {
    use std::sync::{Arc, Mutex};

    use crate::installer::{CommandOutput, CommandRunner, PluginInstaller};

    fn offline_add(profile: &str, action: &str, package: &str) -> Vec<String> {
        vec![
            "plugin".into(),
            profile.into(),
            action.into(),
            "--offline".into(),
            package.into(),
        ]
    }
    fn cache_miss(stdout: &str, stderr: &str) -> bool {
        stdout.contains("ERR_PNPM_NO_OFFLINE_TARBALL")
            || stderr.contains("ERR_PNPM_NO_OFFLINE_TARBALL")
    }

    const OFFLINE_HOOKS: InstallHooks = InstallHooks {
        offline_command: Some(offline_add),
        is_offline_miss: cache_miss,
        ..TEST_INSTALL_HOOKS
    };
    static OFFLINE_SPEC: ProductSpec = ProductSpec {
        install_hooks: &OFFLINE_HOOKS,
        ..TEST_SPEC
    };

    struct ScriptedRunner {
        calls: Mutex<Vec<Vec<String>>>,
        responses: Mutex<Vec<CommandOutput>>,
        profile_dir: PathBuf,
    }

    #[async_trait::async_trait]
    impl CommandRunner for ScriptedRunner {
        async fn run(
            &self,
            _program: &str,
            args: &[String],
            _home: &Path,
        ) -> Result<CommandOutput, String> {
            self.calls.lock().unwrap().push(args.to_vec());
            let response = self.responses.lock().unwrap().remove(0);
            if response.success {
                let target = self
                    .profile_dir
                    .join("node_modules")
                    .join(OFFLINE_SPEC.plugin_package);
                std::fs::create_dir_all(&target).unwrap();
                let staged = Path::new(args.last().unwrap());
                std::fs::copy(staged.join("package.json"), target.join("package.json")).unwrap();
            }
            Ok(response)
        }
    }

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let profile = home.join("profiles").join("work");
    std::fs::create_dir_all(&profile).unwrap();
    let bundle = root.path().join("bundle");
    let cache = root.path().join("cache");
    std::fs::create_dir_all(bundle.join("src")).unwrap();
    std::fs::create_dir_all(bundle.join("locale")).unwrap();
    let kit = bundle.join("node_modules").join(TEST_KIT_PACKAGE);
    std::fs::create_dir_all(kit.join("src")).unwrap();
    std::fs::write(
        kit.join("package.json"),
        r#"{"name":"@example/test-kit","version":"0.1.0"}"#,
    )
    .unwrap();
    std::fs::write(kit.join("index.js"), "export {};\n").unwrap();
    std::fs::write(kit.join("src/mod.js"), "export {};\n").unwrap();
    std::fs::write(bundle.join("index.js"), "export {};\n").unwrap();
    std::fs::write(bundle.join("cordis.patch.yml"), "[]\n").unwrap();
    std::fs::write(bundle.join("icon.svg"), "<svg/>\n").unwrap();
    std::fs::write(bundle.join("src/mod.js"), "export {};\n").unwrap();
    std::fs::write(bundle.join("locale/en.json"), "{}\n").unwrap();
    // Add a second unrelated dependency alongside the bundled one to confirm
    // only staged dependencies are stripped from the prepared manifest.
    let manifest = serde_json::json!({
        "name": OFFLINE_SPEC.plugin_package,
        "version": (OFFLINE_SPEC.bundle_version)(),
        OFFLINE_SPEC.plugin_protocol_key: OFFLINE_SPEC.plugin_protocol,
        "dependencies": {
            TEST_KIT_PACKAGE: "0.1.0",
            "@example/other": "2.0.0"
        }
    });
    std::fs::write(
        bundle.join("package.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // 1. Offline succeeds on the first try -> only one command invoked, and the
    //    staged manifest stripped `TEST_KIT_PACKAGE` while preserving `@example/other`.
    let runner = Arc::new(ScriptedRunner {
        calls: Mutex::new(Vec::new()),
        responses: Mutex::new(vec![CommandOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }]),
        profile_dir: profile.clone(),
    });
    let installer = PluginInstaller::new(
        &OFFLINE_SPEC,
        home.clone(),
        bundle.clone(),
        Some(cache.clone()),
        "test-cli".into(),
        runner.clone(),
    );
    assert_eq!(
        installer.install("work", false).await,
        crate::InstallOutcome::Installed {
            restart_required: true
        }
    );
    let calls = runner.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].contains(&"--offline".to_string()));
    let installed_manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            profile
                .join("node_modules")
                .join(OFFLINE_SPEC.plugin_package)
                .join("package.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(installed_manifest["dependencies"]
        .get(TEST_KIT_PACKAGE)
        .is_none());
    assert_eq!(
        installed_manifest["dependencies"]["@example/other"],
        "2.0.0"
    );

    // 2. Offline fails with a cache miss -> retries with plugin_command.
    let runner = Arc::new(ScriptedRunner {
        calls: Mutex::new(Vec::new()),
        responses: Mutex::new(vec![
            CommandOutput {
                success: false,
                stdout: String::new(),
                stderr: "ERR_PNPM_NO_OFFLINE_TARBALL".into(),
            },
            CommandOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            },
        ]),
        profile_dir: profile.clone(),
    });
    let installer = PluginInstaller::new(
        &OFFLINE_SPEC,
        home.clone(),
        bundle.clone(),
        Some(cache.clone()),
        "test-cli".into(),
        runner.clone(),
    );
    assert_eq!(
        installer.install("work", true).await,
        crate::InstallOutcome::Installed {
            restart_required: true
        }
    );
    let calls = runner.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].contains(&"--offline".to_string()));
    assert!(!calls[1].contains(&"--offline".to_string()));

    // 3. Offline fails with a non-cache-miss error -> does NOT retry.
    let runner = Arc::new(ScriptedRunner {
        calls: Mutex::new(Vec::new()),
        responses: Mutex::new(vec![CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: "ERR_PNPM_NO_PKG_MANIFEST".into(),
        }]),
        profile_dir: profile,
    });
    let installer = PluginInstaller::new(
        &OFFLINE_SPEC,
        home,
        bundle,
        Some(cache),
        "test-cli".into(),
        runner.clone(),
    );
    assert!(matches!(
        installer.install("work", true).await,
        crate::InstallOutcome::Failed { .. }
    ));
    assert_eq!(runner.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn file_copy_reinstall_and_uninstall_round_trip() {
    let home = FileHome::new();
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let adapter = home.adapter();

    // Missing -> reinstall rejects, uninstall is idempotent false.
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(adapter
        .reinstall_bundled_app_server(&rows[0])
        .await
        .is_err());
    assert!(!adapter
        .uninstall_bundled_app_server(&rows[0])
        .await
        .unwrap());

    // Install, then force-reinstall and uninstall.
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.unwrap());
    assert!(adapter
        .reinstall_bundled_app_server(&rows[0])
        .await
        .unwrap());
    assert!(home.installed().is_file());
    assert!(!adapter
        .uninstall_bundled_app_server(&rows[0])
        .await
        .unwrap());
    assert!(!home.installed().exists());
}

#[cfg(unix)]
#[tokio::test]
async fn uninstall_running_package_plugin_fences_incarnation_and_reports_missing() {
    let home = TestHome::new();
    let adapter = home.installer_adapter();
    assert_eq!(
        adapter.install_plugin("work").await,
        crate::InstallOutcome::Installed {
            restart_required: true
        }
    );

    let mut listener = home.listen(INCARNATION);
    let hello = home.hello(INCARNATION);
    let server = tokio::spawn(async move {
        while let Some(socket) = listener.accept().await {
            tokio::spawn(serve_client(socket, hello.clone()));
        }
    });

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.install, InstallState::Installed);
    assert_eq!(
        adapter.app_server_health(row).await.unwrap().state,
        AppServerState::Ready
    );

    let restart_required = adapter
        .uninstall_bundled_app_server(row)
        .await
        .expect("uninstall running package plugin");
    assert!(restart_required);

    let health = adapter.app_server_health(row).await.unwrap();
    assert_eq!(
        health.state,
        AppServerState::Missing,
        "uninstalled running plugin must report Missing, not Update: {health:?}"
    );
    assert!(health.repairable);

    let after = adapter.discover().await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].install,
        InstallState::Unsupported,
        "uninstalled running incarnation must be fenced in discover()"
    );
    assert!(
        adapter.attach(row).await.is_err(),
        "attach() must reject the fenced uninstalled incarnation"
    );

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn uninstall_running_file_copy_plugin_fences_incarnation_and_reports_missing() {
    let home = FileHome::new();
    home.write_install(file_bundle_version());
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let work = home.base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = crate::paths::canonical_profile_path(&work).unwrap();
    let canonical_home = crate::paths::canonical_profile_path(&home.home).unwrap();
    let adapter = home.adapter();

    let (path, listener) = file_listener(&home, "12345678-66666666");
    let hello = file_hello(
        &canonical_home,
        &work,
        "66666666666666666666666666666666",
        file_bundle_version(),
        &["session.list"],
    );
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_client(socket, hello.clone()));
        }
    });

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.install, InstallState::Installed);
    assert_eq!(
        adapter.app_server_health(row).await.unwrap().state,
        AppServerState::Ready
    );

    let restart_required = adapter
        .uninstall_bundled_app_server(row)
        .await
        .expect("uninstall running file-copy plugin");
    assert!(restart_required);

    let health = adapter.app_server_health(row).await.unwrap();
    assert_eq!(
        health.state,
        AppServerState::Missing,
        "uninstalled running file-copy plugin must report Missing, not Update: {health:?}"
    );
    assert!(health.repairable);

    let after = adapter.discover().await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].install,
        InstallState::Unsupported,
        "uninstalled running file-copy incarnation must be fenced in discover()"
    );
    assert!(
        adapter.attach(row).await.is_err(),
        "attach() must reject the fenced uninstalled file-copy incarnation"
    );

    server.abort();
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn file_copy_reinstall_while_running_fences_incarnation_and_reports_restart() {
    let home = FileHome::new();
    home.write_install(file_bundle_version());
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let work = home.base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = crate::paths::canonical_profile_path(&work).unwrap();
    let canonical_home = crate::paths::canonical_profile_path(&home.home).unwrap();
    let adapter = home.adapter();

    let (path, listener) = file_listener(&home, "12345678-77777777");
    let hello = file_hello(
        &canonical_home,
        &work,
        "77777777777777777777777777777777",
        file_bundle_version(),
        &["session.list"],
    );
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_client(socket, hello.clone()));
        }
    });

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.install, InstallState::Installed);
    assert_eq!(
        adapter.app_server_health(row).await.unwrap().state,
        AppServerState::Ready
    );

    let restart_required = adapter
        .reinstall_bundled_app_server(row)
        .await
        .expect("reinstall running file-copy plugin");
    assert!(restart_required);

    let health = adapter.app_server_health(row).await.unwrap();
    assert_eq!(
        health.state,
        AppServerState::Restart,
        "reinstalled running file-copy plugin must report Restart, not Ready: {health:?}"
    );
    assert!(!health.repairable);

    let after = adapter.discover().await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].install,
        InstallState::Unsupported,
        "reinstalled running file-copy incarnation must be fenced in discover()"
    );
    assert!(
        adapter.attach(row).await.is_err(),
        "attach() must reject the fenced pre-reinstall file-copy incarnation"
    );

    server.abort();
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn failed_package_manager_install_does_not_fence_live_incarnation() {
    use std::os::unix::fs::PermissionsExt;

    let home = TestHome::new();
    let ok_adapter = home.installer_adapter();
    assert_eq!(
        ok_adapter.install_plugin("work").await,
        crate::InstallOutcome::Installed {
            restart_required: true
        }
    );

    let fail_script = home.home.join("fail-installer.sh");
    std::fs::write(&fail_script, "#!/bin/sh\necho 'install boom' >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let adapter = AppServerAdapter::with_runtime(
        home.config()
            .with_product_bin(fail_script.to_str().unwrap()),
        Some(home.run.clone()),
    )
    .unwrap();

    let mut listener = home.listen(INCARNATION);
    let hello = home.hello(INCARNATION);
    let server = tokio::spawn(async move {
        while let Some(socket) = listener.accept().await {
            tokio::spawn(serve_client(socket, hello.clone()));
        }
    });

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.install, InstallState::Installed);
    assert_eq!(
        adapter.app_server_health(row).await.unwrap().state,
        AppServerState::Ready
    );

    assert!(
        adapter.reinstall_bundled_app_server(row).await.is_err(),
        "failing package manager script must return Err"
    );

    // A failed install must NOT fence the still-running live incarnation.
    let after = adapter.discover().await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].install,
        InstallState::Installed,
        "failed package-manager install must not fence live incarnation in discover()"
    );
    assert_eq!(
        adapter.app_server_health(row).await.unwrap().state,
        AppServerState::Ready,
        "failed package-manager install must keep health Ready, not Restart"
    );

    server.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn file_copy_reinstall_fence_persists_across_adapter_restart() {
    let home = FileHome::new();
    home.write_install(file_bundle_version());
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let work = home.base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = crate::paths::canonical_profile_path(&work).unwrap();
    let canonical_home = crate::paths::canonical_profile_path(&home.home).unwrap();

    let (path, listener) = file_listener(&home, "12345678-88888888");
    let hello = file_hello(
        &canonical_home,
        &work,
        "88888888888888888888888888888888",
        file_bundle_version(),
        &["session.list"],
    );
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_client(socket, hello.clone()));
        }
    });

    // First adapter instance reinstalls while the live peer is running.
    let row = {
        let adapter = home.adapter();
        let rows = adapter.discover().await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = rows[0].clone();
        assert_eq!(
            adapter.app_server_health(&row).await.unwrap().state,
            AppServerState::Ready
        );
        let restart_required = adapter
            .reinstall_bundled_app_server(&row)
            .await
            .expect("reinstall running file-copy plugin");
        assert!(restart_required);
        row
    };

    // Simulate Hub restart: brand-new AppServerAdapter against the SAME
    // still-running peer must still enforce the persisted restart fence.
    let restarted = home.adapter();
    let health = restarted.app_server_health(&row).await.unwrap();
    assert_eq!(
        health.state,
        AppServerState::Restart,
        "restarted adapter must still report Restart for fenced file-copy incarnation: {health:?}"
    );
    assert!(!health.repairable);

    let after = restarted.discover().await.unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(
        after[0].install,
        InstallState::Unsupported,
        "restarted adapter must still fence the pre-reinstall incarnation in discover()"
    );
    assert!(
        restarted.attach(&row).await.is_err(),
        "restarted adapter must still reject attach() for the fenced incarnation"
    );

    // Ensure the product's plugin auto-load directory was NOT polluted with marker files.
    let plugin_dir = home.installed().parent().unwrap().to_path_buf();
    let plugin_entries: Vec<_> = std::fs::read_dir(&plugin_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        plugin_entries,
        vec![FILE_INSTALL.bundle_relative_file.to_string()],
        "plugin auto-load dir must not be polluted with restart markers: {plugin_entries:?}"
    );

    server.abort();
    let _ = std::fs::remove_file(&path);
}

#[cfg(unix)]
#[tokio::test]
async fn file_copy_explicit_restart_marker_dir_persists_without_touching_plugin_dir() {
    let home = FileHome::new();
    home.write_install(file_bundle_version());
    FILE_PLATFORM.with(|cell| cell.set(true));
    FILE_BINARY.with(|cell| cell.set(true));
    let work = home.base.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let work = crate::paths::canonical_profile_path(&work).unwrap();
    let canonical_home = crate::paths::canonical_profile_path(&home.home).unwrap();
    let marker_dir = home.base.join("hub-state").join("opencode-markers");

    let (path, listener) = file_listener(&home, "12345678-99999999");
    let hello = file_hello(
        &canonical_home,
        &work,
        "99999999999999999999999999999999",
        file_bundle_version(),
        &["session.list"],
    );
    let server = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve_client(socket, hello.clone()));
        }
    });

    let make_adapter = || {
        AppServerAdapter::with_runtime(
            home.config().with_restart_marker_dir(&marker_dir),
            Some(home.run.clone()),
        )
        .unwrap()
    };

    let row = {
        let adapter = make_adapter();
        let rows = adapter.discover().await.unwrap();
        assert_eq!(rows.len(), 1);
        let row = rows[0].clone();
        assert!(adapter.reinstall_bundled_app_server(&row).await.unwrap());
        row
    };

    assert!(
        std::fs::read_dir(&marker_dir).unwrap().next().is_some(),
        "restart marker must be persisted in the explicit Hub-owned restart_marker_dir"
    );

    let restarted = make_adapter();
    assert_eq!(
        restarted.app_server_health(&row).await.unwrap().state,
        AppServerState::Restart
    );
    assert!(restarted.attach(&row).await.is_err());

    server.abort();
    let _ = std::fs::remove_file(&path);
}
