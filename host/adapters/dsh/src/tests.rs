//! Hermetic integration-style tests for the thin DSH adapter crate.
//!
//! Every test that constructs an adapter through the environment installs an
//! isolated `HOME`/`DSH_HOME` so discovery, runtime-directory resolution and the
//! legacy scans never observe the developer machine's real DSH installation.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use whalerein_hub::{AgentAdapter, InstallState};
use whalerein_hub_app_server::AppServerConfig;

use crate::spec::{installer_spec, DSH_SPEC};
use crate::{DshAdapter, DshConfig, DshConnection, InstallOutcome};

/// Environment variables that steer DSH home, runtime and legacy discovery.
const ISOLATED_VARS: [&str; 8] = [
    "HOME",
    "USERPROFILE",
    "DSH_HOME",
    "DSH_APP_SERVER_RUN_DIR",
    "WHALEREIN_APP_SERVER_RUN_DIR",
    "XDG_RUNTIME_DIR",
    "LOCALAPPDATA",
    "APPDATA",
];

/// Serializes tests that mutate process-wide environment variables.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    /// Point every product home/runtime lookup at `home` and clear overrides.
    fn isolated(home: &Path) -> Self {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = ISOLATED_VARS
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        for name in ISOLATED_VARS {
            std::env::remove_var(name);
        }
        std::env::set_var("HOME", home);
        std::env::set_var("USERPROFILE", home);
        std::env::set_var("DSH_HOME", home);
        Self { saved, _lock: lock }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn profile_path(home: &Path, name: &str) -> PathBuf {
    home.join("profiles").join(name)
}

fn create_profile(home: &Path, name: &str) -> PathBuf {
    let path = profile_path(home, name);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn package_dir(profile: &Path) -> PathBuf {
    profile.join("node_modules").join(DSH_SPEC.plugin_package)
}

/// Write the package manifest the engine treats as an installed plugin.
fn write_install(profile: &Path, version: &str, protocol: u64) {
    let directory = package_dir(profile);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("package.json"),
        format!(
            r#"{{"name":"{}","version":"{version}","{}":{protocol}}}"#,
            DSH_SPEC.plugin_package, DSH_SPEC.plugin_protocol_key
        ),
    )
    .unwrap();
}

fn write_compatible_install(profile: &Path) {
    write_install(
        profile,
        (DSH_SPEC.bundle_version)(),
        DSH_SPEC.plugin_protocol,
    );
}

#[test]
fn config_builders_keep_their_dsh_surface() {
    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("bundle");
    let home = root.path().join("home");
    let cache = home.join("cache");

    let mut config = DshConfig::new(&bundle)
        .with_dsh_home(&home)
        .with_dsh_bin("/opt/dsh/bin/dsh");
    assert_eq!(config.dsh_home(), Some(home.as_path()));
    assert_eq!(config.dsh_bin(), "/opt/dsh/bin/dsh");
    assert_eq!(config.bundle_dir, bundle);
    assert_eq!(config.spec.product, "dsh");

    config.bundle_cache = Some(cache.clone());
    assert_eq!(config.bundle_cache.as_deref(), Some(cache.as_path()));

    let generic: AppServerConfig = config.into();
    assert_eq!(generic.product_bin, "/opt/dsh/bin/dsh");
    assert_eq!(generic.product_home.as_deref(), Some(home.as_path()));
    assert_eq!(generic.bundle_cache.as_deref(), Some(cache.as_path()));
}

#[tokio::test]
async fn new_discovers_an_offline_profile_under_the_isolated_home() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let profile = create_profile(&home, "work");
    let guard = EnvGuard::isolated(&home);

    let adapter = DshAdapter::new(DshConfig::new(root.path().join("bundle"))).unwrap();
    assert_eq!(adapter.product_key(), "dsh");
    assert_eq!(adapter.display_name(), "DSH");
    assert_eq!(adapter.endpoint_label(), Some("DSH bridge"));
    assert!(!adapter.keep_unavailable_candidates());
    assert_eq!(adapter.inner().spec().product, "dsh");

    let candidates = adapter.discover().await.unwrap();
    assert_eq!(candidates.len(), 1);
    let candidate = &candidates[0];
    assert_eq!(candidate.product, "dsh");
    assert_eq!(candidate.profile, "work");
    assert_eq!(candidate.display_hint, "work");
    assert_eq!(candidate.label, "DSH · work");
    assert_eq!(candidate.install, InstallState::InstalledWithoutPlugin);
    assert!(!candidate.live);
    assert_eq!(
        candidate.locator.as_deref(),
        Some(profile.canonicalize().unwrap().to_str().unwrap())
    );
    assert!(!adapter.can_start(candidate));
    drop(guard);
}

#[tokio::test]
async fn health_projects_missing_update_unhealthy_conflict_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    create_profile(&home, "missing");
    let stale = create_profile(&home, "stale");
    write_install(&stale, "0.0.1", DSH_SPEC.plugin_protocol);
    let broken = create_profile(&home, "broken");
    std::fs::create_dir_all(package_dir(&broken)).unwrap();
    let conflict = create_profile(&home, "conflict");
    write_compatible_install(&conflict);
    std::fs::write(
        conflict.join("package.json"),
        format!(
            r#"{{"dependencies":{{"{}":"1.0.0"}}}}"#,
            DSH_SPEC.legacy_packages[0]
        ),
    )
    .unwrap();
    let restart = create_profile(&home, "restart");
    write_compatible_install(&restart);
    let guard = EnvGuard::isolated(&home);

    let adapter = DshAdapter::new(DshConfig::new(root.path().join("bundle"))).unwrap();
    let candidates = adapter.discover().await.unwrap();
    assert_eq!(candidates.len(), 5);
    let candidate = |name: &str| {
        candidates
            .iter()
            .find(|candidate| candidate.profile == name)
            .unwrap_or_else(|| panic!("discovered profile {name}"))
    };

    let missing = adapter
        .app_server_health(candidate("missing"))
        .await
        .unwrap();
    assert_eq!(
        missing.state,
        whalerein_hub_app_server::AppServerState::Missing
    );
    assert!(missing.repairable);
    assert_eq!(missing.detail, None);
    assert_eq!(missing.installed_version, None);

    let update = adapter.app_server_health(candidate("stale")).await.unwrap();
    assert_eq!(
        update.state,
        whalerein_hub_app_server::AppServerState::Update
    );
    assert_eq!(update.installed_version.as_deref(), Some("0.0.1"));
    assert!(update.repairable);

    let unhealthy = adapter
        .app_server_health(candidate("broken"))
        .await
        .unwrap();
    assert_eq!(
        unhealthy.state,
        whalerein_hub_app_server::AppServerState::Unhealthy
    );
    assert_eq!(
        unhealthy.detail.as_deref(),
        Some("DSH App Server package files could not be resolved.")
    );
    assert!(unhealthy.repairable);

    let both = adapter
        .app_server_health(candidate("conflict"))
        .await
        .unwrap();
    assert_eq!(
        both.state,
        whalerein_hub_app_server::AppServerState::Conflict
    );
    assert_eq!(
        both.detail.as_deref(),
        Some("Both DSH plugins are installed. Repair this profile and restart DSH.")
    );
    assert!(both.repairable);

    let restart = adapter
        .app_server_health(candidate("restart"))
        .await
        .unwrap();
    assert_eq!(
        restart.state,
        whalerein_hub_app_server::AppServerState::Restart
    );
    assert!(!restart.repairable);

    let all = adapter
        .app_server_healths(&candidates.iter().collect::<Vec<_>>())
        .await
        .unwrap();
    assert_eq!(all.len(), candidates.len());
    assert!(all.iter().all(Option::is_some));

    let mut locatorless = candidates[0].clone();
    locatorless.locator = None;
    assert!(adapter.app_server_health(&locatorless).await.is_none());
    drop(guard);
}

#[tokio::test]
async fn install_and_setup_surface_dsh_specific_copy() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    create_profile(&home, "work");
    create_profile(&home, "restart");
    write_compatible_install(&profile_path(&home, "restart"));
    let guard = EnvGuard::isolated(&home);

    let adapter = DshAdapter::new(DshConfig::new(root.path().join("bundle"))).unwrap();
    assert_eq!(
        adapter.install_plugin("../escape").await,
        InstallOutcome::Unsupported {
            detail: "Invalid DSH profile name.".into()
        }
    );
    assert_eq!(
        adapter.install_plugin("absent").await,
        InstallOutcome::Unsupported {
            detail: "The DSH profile does not exist. Open it once first.".into()
        }
    );
    assert_eq!(
        adapter.uninstall_plugin("absent").await,
        Err("The DSH profile is unavailable.".to_string())
    );

    let candidates = adapter.discover().await.unwrap();
    let work = candidates
        .iter()
        .find(|candidate| candidate.profile == "work")
        .unwrap();
    let restart = candidates
        .iter()
        .find(|candidate| candidate.profile == "restart")
        .unwrap();

    let mut foreign = work.clone();
    foreign.product = "codex".into();
    assert_eq!(
        adapter.install_candidate_plugin(&foreign).await,
        InstallOutcome::Failed {
            detail: "The DSH profile is unavailable.".into()
        }
    );

    let mut locatorless = work.clone();
    locatorless.locator = None;
    assert_eq!(
        adapter.apply_bundled_app_server(&locatorless).await,
        Err("The DSH profile is unavailable.".to_string())
    );
    assert_eq!(
        adapter.apply_bundled_app_server(restart).await,
        Err("This DSH profile does not need App Server setup right now.".to_string())
    );
    assert_eq!(
        adapter.apply_bundled_app_server(work).await,
        Err("The bundled DSH App Server manifest is invalid.".to_string())
    );
    drop(guard);
}

#[tokio::test]
async fn attach_rejects_offline_profiles_without_reaching_the_runtime() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    create_profile(&home, "work");
    let guard = EnvGuard::isolated(&home);

    let adapter = DshAdapter::new(DshConfig::new(root.path().join("bundle"))).unwrap();
    let candidates = adapter.discover().await.unwrap();
    let candidate = &candidates[0];
    assert!(matches!(
        adapter.attach(candidate).await,
        Err(whalerein_hub::AdapterError::AttachmentRejected(message))
            if message == "invalid DSH App Server endpoint"
    ));

    let bare = DshAdapter::with_runtime(
        DshConfig::new(root.path().join("bundle")).with_dsh_home(&home),
        None,
    )
    .unwrap();
    assert!(matches!(
        bare.attach(candidate).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    drop(guard);
}

#[test]
fn installer_spec_exposes_the_dsh_install_view() {
    let installer = installer_spec();
    assert_eq!(installer.plugin_package, "@whalerein/dsh-app-server");
    assert_eq!(installer.plugin_protocol_key, "dshAppServerProtocol");
    assert_eq!(installer.plugin_protocol, 1);
    assert_eq!(installer.executable_env, "DSH_HOME");
    assert_eq!(installer.executable, "dsh");
    assert_eq!(installer.legacy_packages, &["@whalerein/hub-dsh-bridge"]);
    assert_eq!(
        (installer.plugin_command)("work", "add", "@whalerein/dsh-app-server"),
        [
            "plugin",
            "--profile",
            "work",
            "add",
            "--prefer-offline",
            "@whalerein/dsh-app-server"
        ]
    );
    assert_eq!(
        (installer.plugin_command)("work", "remove", "@whalerein/dsh-app-server"),
        [
            "plugin",
            "--profile",
            "work",
            "remove",
            "--prefer-offline",
            "@whalerein/dsh-app-server"
        ]
    );
    assert_eq!(
        (installer.hooks.offline_command.unwrap())("work", "add", "@whalerein/dsh-app-server"),
        [
            "plugin",
            "--profile",
            "work",
            "add",
            "--offline",
            "@whalerein/dsh-app-server"
        ]
    );
    assert_eq!(
        (installer.hooks.offline_command.unwrap())("work", "remove", "@whalerein/dsh-app-server"),
        [
            "plugin",
            "--profile",
            "work",
            "remove",
            "--offline",
            "@whalerein/dsh-app-server"
        ]
    );
    assert!((installer.hooks.is_offline_miss)(
        "",
        "ERR_PNPM_NO_OFFLINE_TARBALL"
    ));
    assert!((installer.hooks.is_offline_miss)(
        "ERR_PNPM_NO_OFFLINE_META",
        ""
    ));
    assert!(!(installer.hooks.is_offline_miss)(
        "",
        "ERR_PNPM_NO_PKG_MANIFEST"
    ));
    assert_eq!((installer.hooks.minimum_version)(), None);
    assert_eq!(
        installer.bundle_layout.dependencies[0].package,
        "@whalerein/app-server-kit"
    );
}

#[test]
fn command_failures_are_classified_for_dsh() {
    let hooks = &DSH_SPEC.install_hooks;
    let audit = (hooks.command_failure)(
        "cannot resolve profile bundle \"@example/plugin\" from /private/fixture",
        "",
    );
    assert!(audit.contains("@example/plugin"));
    assert!(audit.contains("Restore that plugin in DSH"));
    assert!(!audit.contains("/private/fixture"));

    assert_eq!(
        (hooks.command_failure)("", "dsh: pnpm was not found"),
        "DSH could not find pnpm. Make pnpm available to this DSH installation and retry."
    );
    let coded = (hooks.command_failure)("ERR_PNPM_FETCH_404", "");
    assert!(coded.contains("ERR_PNPM_FETCH_404"));
    assert!(coded.contains("DSH plugin manager"));

    let fallback = (hooks.command_failure)("", "unclassified failure");
    assert_eq!(
        fallback,
        "DSH could not install the App Server. Check this profile in the DSH plugin manager and retry."
    );

    // An invalid, empty or over-long bundle name is not echoed back.
    for output in [
        "cannot resolve profile bundle \"bad name!\" from /private/fixture",
        "cannot resolve profile bundle \"\" from /private/fixture",
        &format!(
            "cannot resolve profile bundle \"{}\" from /private/fixture",
            "a".repeat(215)
        ),
    ] {
        assert_eq!((hooks.command_failure)(output, ""), fallback);
    }
    assert_eq!(
        (hooks.find_audit_id)("cannot resolve profile bundle \"@example/plugin\""),
        Some("@example/plugin".to_string())
    );
    assert_eq!((hooks.find_audit_id)("no bundle here"), None);
}

#[test]
fn legacy_conflicts_cover_files_dependencies_and_bundle_declarations() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("profiles").join("work");
    std::fs::create_dir_all(&profile).unwrap();
    let legacy = DSH_SPEC.legacy_packages[0];
    let conflict = DSH_SPEC.install_hooks.legacy_conflict;

    // A profile without a manifest and with unparsable or unrelated manifests
    // has no legacy plugin.
    assert!(!conflict(&profile));
    std::fs::write(profile.join("package.json"), "not json").unwrap();
    assert!(!conflict(&profile));
    std::fs::write(
        profile.join("package.json"),
        r#"{"dependencies":{},"dsh":{"profile":{"bundles":["@other/plugin"]}}}"#,
    )
    .unwrap();
    assert!(!conflict(&profile));
    std::fs::write(
        profile.join("package.json"),
        format!(r#"{{"dsh":{{"profile":{{"bundles":"{legacy}"}}}}}}"#),
    )
    .unwrap();
    assert!(!conflict(&profile));

    // A declared dependency, a declared Cordis bundle and package files on
    // disk are all conflicts.
    std::fs::write(
        profile.join("package.json"),
        format!(r#"{{"dependencies":{{"{legacy}":"1.0.0"}}}}"#),
    )
    .unwrap();
    assert!(conflict(&profile));
    std::fs::write(
        profile.join("package.json"),
        format!(r#"{{"dsh":{{"profile":{{"bundles":["{legacy}"]}}}}}}"#),
    )
    .unwrap();
    assert!(conflict(&profile));
    std::fs::write(profile.join("package.json"), "{}").unwrap();
    std::fs::create_dir_all(profile.join("node_modules").join(legacy)).unwrap();
    assert!(conflict(&profile));
}

#[test]
fn legacy_runtime_dirs_are_platform_scoped_and_env_driven() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let guard = EnvGuard::isolated(&home);
    let dirs = (DSH_SPEC.legacy_runtime_dirs)();

    #[cfg(target_os = "macos")]
    {
        assert_eq!(dirs, vec![home.join(".dsh-as")]);
        std::env::set_var("HOME", "");
        assert!(dirs_cached().is_empty());
        std::env::set_var("HOME", &home);
    }
    #[cfg(target_os = "linux")]
    {
        assert_eq!(dirs, vec![home.join(".cache").join("dsh-as")]);
        let xdg = root.path().join("xdg");
        std::env::set_var("XDG_RUNTIME_DIR", &xdg);
        assert_eq!((DSH_SPEC.legacy_runtime_dirs)(), vec![xdg.join("dsh-as")]);
        std::env::set_var("XDG_RUNTIME_DIR", "");
        std::env::set_var("HOME", "");
        assert!(dirs_cached().is_empty());
        std::env::set_var("HOME", &home);
    }
    #[cfg(windows)]
    {
        assert!(dirs.iter().all(|dir| dir.ends_with("dsh-app-server\\run")));
    }
    #[cfg(not(any(unix, windows)))]
    assert!(dirs.is_empty());
    drop(guard);
}

#[cfg(unix)]
fn dirs_cached() -> Vec<PathBuf> {
    (DSH_SPEC.legacy_runtime_dirs)()
}

#[test]
fn connection_alias_and_hooks_are_usable() {
    fn accepts_connection(_: Option<&DshConnection>) {}
    accepts_connection(None);
    assert!(std::any::type_name::<Option<DshConnection>>().contains("AppServerConnection"));
    let failure: fn(&str, &str) -> String = DSH_SPEC.install_hooks.command_failure;
    assert!(failure("", "x").starts_with("DSH could not install the App Server"));
}

/// A minimal v1 App Server peer for the live-runtime journeys. It answers the
/// initialize handshake and the read methods discovery/health use, reporting
/// the plugin package version it runs as `server_version`.
#[cfg(unix)]
struct FakeDshPeer {
    base: tempfile::TempDir,
    home: PathBuf,
    profile: PathBuf,
    run: PathBuf,
    server: tokio::task::JoinHandle<()>,
}

#[cfg(unix)]
impl Drop for FakeDshPeer {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[cfg(unix)]
async fn start_dsh_peer(server_version: &str) -> FakeDshPeer {
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    const PROFILE_ID: &str = "11111111111111111111111111111111";
    const INCARNATION: &str = "22222222222222222222222222222222";

    let base = tempfile::Builder::new()
        .prefix("wr-dsh-hub-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = base.path().join("home");
    let profile = home.join("profiles").join("work");
    std::fs::create_dir_all(&profile).unwrap();
    let home = home.canonicalize().unwrap();
    let profile = profile.canonicalize().unwrap();
    let run = base.path().join("run");
    std::fs::create_dir(&run).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = run.join("s.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let hello = serde_json::json!({
        "protocol_version": 1,
        "server_version": server_version,
        "product": "dsh",
        "display_name": "DSH",
        "projection": DSH_SPEC.projection,
        "profile": "work",
        "profile_id": PROFILE_ID,
        "profile_dir": profile,
        "home_dir": home,
        "incarnation_id": INCARNATION,
        "product_version": "0.3.0",
        "capabilities": [
            "session.list", "session.state", "session.send", "queue.read",
            "queue.update", "session.create"
        ],
        "features": {
            "live_text": false, "live_reasoning": false, "tool_activity": false,
            "conversation_notices": false, "attachments": false
        }
    });
    let server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let hello = hello.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(socket);
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: serde_json::Value = match serde_json::from_str(&line) {
                        Ok(value) => value,
                        Err(_) => break,
                    };
                    let method = request["method"].as_str().unwrap_or_default();
                    let result = match method {
                        "initialize" => hello.clone(),
                        "ping" => serde_json::json!({"ok": true, "incarnation_id": INCARNATION}),
                        "session.list" => serde_json::json!({"items": [], "complete": true}),
                        "session.state" => serde_json::json!({
                            "state": {"active": true, "running": false, "phase": "idle"}
                        }),
                        _ => serde_json::json!({"ok": true}),
                    };
                    let frame = serde_json::json!({
                        "jsonrpc": "2.0", "id": request["id"], "result": result
                    });
                    if writer
                        .write_all(format!("{frame}\n").as_bytes())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    FakeDshPeer {
        base,
        home,
        profile,
        run,
        server,
    }
}

/// A live DSH process in plugin `Conflict` or post-repair `Restart` must stay
/// visible through `Hub::discover` so Settings can project its health and the
/// Repair/Restart state. Before the fix the adapter reported the live row but
/// `Hub::discover` dropped every `Unsupported` candidate, hiding the running
/// profile; a stopped peer must not leave a live ghost row behind.
#[cfg(unix)]
#[tokio::test]
async fn hub_discover_keeps_live_dsh_conflict_and_restart_rows() {
    use sha2::{Digest, Sha256};
    use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};
    use whalerein_hub_app_server::AppServerState;

    const INCARNATION: &str = "22222222222222222222222222222222";

    let root = tempfile::tempdir().unwrap();
    let _guard = EnvGuard::isolated(&root.path().join("env-home"));
    let peer = start_dsh_peer((DSH_SPEC.bundle_version)()).await;
    write_compatible_install(&peer.profile);
    let legacy = peer
        .profile
        .join("node_modules")
        .join(DSH_SPEC.legacy_packages[0]);
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(
        legacy.join("package.json"),
        format!(r#"{{"name":"{}"}}"#, DSH_SPEC.legacy_packages[0]),
    )
    .unwrap();
    let cache = peer.base.path().join("cache");
    let mut config = DshConfig::new(peer.base.path().join("bundle")).with_dsh_home(&peer.home);
    config.bundle_cache = Some(cache.clone());
    let adapter = std::sync::Arc::new(
        DshAdapter::with_runtime(config.clone(), Some(peer.run.clone())).unwrap(),
    );
    let state = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(state.path())).unwrap();
    hub.set_authority(
        AuthorityId::parse("cloud:acct:ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    hub.register_adapter(adapter.clone()).unwrap();

    // Both plugins installed, new plugin live -> Conflict is repairable and
    // the live row reaches discovery, but it cannot be attached yet.
    let found = hub.discover().await.unwrap();
    assert_eq!(
        found.len(),
        1,
        "a live DSH conflict row must reach Hub::discover: {found:?}"
    );
    assert_eq!(found[0].candidate.product, "dsh");
    assert!(found[0].candidate.live);
    let health = adapter
        .app_server_health(&found[0].candidate)
        .await
        .unwrap();
    assert_eq!(health.state, AppServerState::Conflict, "{health:?}");
    assert!(health.repairable);
    assert_eq!(
        health.detail.as_deref(),
        Some("Both DSH plugins are installed. Repair this profile and restart DSH.")
    );
    assert!(
        hub.attach(&found[0]).await.is_err(),
        "a conflict row is visible for repair but must not attach"
    );

    // Post-repair: the legacy package is gone and the old incarnation is
    // fenced by the restart marker. The live row must still reach discovery
    // with Restart health and stay unattachable until DSH restarts.
    std::fs::remove_dir_all(&legacy).unwrap();
    std::fs::create_dir_all(&cache).unwrap();
    let digest = Sha256::digest(peer.profile.as_os_str().as_encoded_bytes());
    let marker = cache.join(format!("restart-{}", hex::encode(digest)));
    std::fs::write(&marker, INCARNATION).unwrap();
    let found = hub.discover().await.unwrap();
    assert_eq!(
        found.len(),
        1,
        "a live post-repair Restart row must reach Hub::discover: {found:?}"
    );
    assert!(found[0].candidate.live);
    let health = adapter
        .app_server_health(&found[0].candidate)
        .await
        .unwrap();
    assert_eq!(health.state, AppServerState::Restart, "{health:?}");
    assert!(
        hub.attach(&found[0]).await.is_err(),
        "a fenced old incarnation must not attach"
    );

    // Once the peer is really gone no live ghost row may remain.
    peer.server.abort();
    let _ = std::fs::remove_file(peer.run.join("s.sock"));
    let found = hub.discover().await.unwrap();
    assert!(
        found.iter().all(|source| !source.candidate.live),
        "a stopped DSH peer must not leave a live row behind: {found:?}"
    );
}
