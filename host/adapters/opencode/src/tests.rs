// Process-wide environment variables are serialized by a standard mutex. Every
// test runtime here is current-thread, so holding the guard across an await only
// serializes the test body and never blocks the executor.
#![allow(clippy::await_holding_lock)]

//! Hermetic tests for the OpenCode product spec and file-copy installation.
//!
//! Adapter tests use an explicit product-home override, so discovery, health
//! and installation never observe the developer machine's real OpenCode config
//! directory. The only process-wide environment the adapter reads is the
//! `WHALEREIN_OPENCODE_BIN` test seam, which [`EnvGuard`] serializes.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use whalerein_hub::{AgentAdapter, InstallState, OperationKind};
use whalerein_hub_app_server::spec::{executable_on_path, InstallStrategy};
use whalerein_hub_app_server::{AppServerState, InstallOutcome};

use crate::spec::{
    OPENCODE_APP_ENV, OPENCODE_BIN_ENV, OPENCODE_INSTALLED_FILE, OPENCODE_INSTALL_RELATIVE_PATH,
    OPENCODE_PLUGIN_FILE, OPENCODE_SETUP_LABEL, OPENCODE_SETUP_PROFILE, OPENCODE_SPEC,
    OPENCODE_SPEC_REF, OPENCODE_VERSION_MARKER,
};
use crate::{config, OpencodeAdapter};

/// Serializes tests that mutate process-wide environment variables.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn new(names: &[&'static str]) -> Self {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved = names
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        for name in names {
            std::env::remove_var(name);
        }
        Self { saved, _lock: lock }
    }

    fn set_path(&self, name: &str, value: Option<&Path>) {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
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

fn plugin_source(version: &str) -> String {
    format!(
        "{OPENCODE_VERSION_MARKER}version={version} protocol=1 \
         projection=whalerein/app-server/v1 product=opencode\n\
         export default async function () {{ return {{}} }}\n"
    )
}

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    home: PathBuf,
    bundle: PathBuf,
    binary: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        #[cfg(unix)]
        let temp = tempfile::Builder::new()
            .prefix("wr-opencode-")
            .tempdir_in("/tmp")
            .unwrap();
        #[cfg(not(unix))]
        let temp = tempfile::Builder::new()
            .prefix("wr-opencode-")
            .tempdir()
            .unwrap();
        let base = temp.path().canonicalize().unwrap();
        let home = base.join("config").join("opencode");
        let bundle = base.join("bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(
            bundle.join(OPENCODE_PLUGIN_FILE),
            plugin_source(env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION")),
        )
        .unwrap();
        let binary = base.join("bin").join("opencode");
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();
        Self {
            _temp: temp,
            base,
            home,
            bundle,
            binary,
        }
    }

    fn adapter(&self) -> OpencodeAdapter {
        OpencodeAdapter::with_runtime(
            config(self.bundle.clone()).with_product_home(&self.home),
            Some(self.base.join("run")),
        )
        .unwrap()
    }

    fn installed(&self) -> PathBuf {
        self.home.join(OPENCODE_INSTALL_RELATIVE_PATH)
    }

    fn write_install(&self, version: &str) {
        let path = self.installed();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, plugin_source(version)).unwrap();
    }
}

#[test]
fn spec_carries_the_frozen_product_identity() {
    assert_eq!(OPENCODE_SPEC.product, "opencode");
    assert_eq!(OPENCODE_SPEC.display_name, "OpenCode");
    assert_eq!(OPENCODE_SPEC.endpoint_label, "OpenCode bridge");
    assert_eq!(OPENCODE_SPEC.projection, "whalerein/app-server/v1");
    assert_eq!(OPENCODE_SPEC.runtime_dir_name, "opencode");
    assert!(OPENCODE_SPEC.runtime_envs.is_empty());
    assert!(OPENCODE_SPEC.home_envs.is_empty());
    assert!(OPENCODE_SPEC.legacy_packages.is_empty());
    assert!((OPENCODE_SPEC.legacy_runtime_dirs)().is_empty());
    assert_eq!(OPENCODE_SPEC.ready_capability, "session.list");
    assert_eq!(OPENCODE_SPEC.executable, "opencode");
    assert_eq!(OPENCODE_SPEC.pipe_base, "");
    assert_eq!(OPENCODE_SPEC.pipe_executable_rel, "");
    assert_eq!(
        (OPENCODE_SPEC.bundle_version)(),
        env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION")
    );
    assert_eq!((OPENCODE_SPEC.platform_supported)(), cfg!(unix));
    assert!((OPENCODE_SPEC.plugin_command)("opencode", "add", "pkg").is_empty());
    assert_eq!(OPENCODE_SPEC_REF.product, OPENCODE_SPEC.product);
    assert!(OPENCODE_SPEC.setup_candidate.is_some());

    let InstallStrategy::FileCopy(file) = OPENCODE_SPEC.install else {
        panic!("OpenCode installs by file copy");
    };
    assert_eq!(file.bundle_relative_file, OPENCODE_PLUGIN_FILE);
    assert_eq!(file.install_relative_path, OPENCODE_INSTALL_RELATIVE_PATH);
    assert_eq!(
        file.install_relative_path,
        "plugins/whalerein-opencode-app-server.js"
    );
    assert_eq!(OPENCODE_INSTALLED_FILE, "whalerein-opencode-app-server.js");
    assert_eq!(OPENCODE_PLUGIN_FILE, "whalerein-opencode-app-server.mjs");
    assert_eq!(file.version_marker, OPENCODE_VERSION_MARKER);

    // Capability map: RFC Core required group + model.*, question.answer,
    // attachment.* — no fork, queue, or wait groups.
    for method in [
        "session.list",
        "session.create",
        "session.history",
        "session.state",
        "session.watch",
        "session.send",
        "session.cancel",
        "session.message_reply",
        "model.list",
        "model.read",
        "model.select",
        "approval.decide",
        "question.answer",
        "attachment.open",
        "attachment.pull",
        "attachment.close",
    ] {
        assert!(
            OPENCODE_SPEC
                .operation_map
                .iter()
                .any(|(mapped, _)| *mapped == method),
            "{method} must be mapped"
        );
    }
    for (method, kind) in OPENCODE_SPEC.operation_map {
        assert!(
            *method != "session.fork"
                && !method.starts_with("queue.")
                && !method.starts_with("session.wait"),
            "{method} must not be mapped"
        );
        assert!(!matches!(kind, OperationKind::Unknown(_)));
    }
    assert_eq!(
        OPENCODE_SPEC
            .operation_map
            .iter()
            .find(|(method, _)| *method == "session.message_reply")
            .map(|(_, kind)| kind.clone()),
        Some(OperationKind::ReadMessageReply)
    );
    // Mirrors the plugin's BULK_METHODS set exactly.
    assert_eq!(
        OPENCODE_SPEC.bulk_methods,
        ["session.state", "session.send", "session.history"].as_slice()
    );
    assert_eq!(
        OPENCODE_SPEC.fenced_methods,
        [
            "session.send",
            "session.cancel",
            "model.select",
            "approval.decide",
            "question.answer",
            "question.cancel",
        ]
        .as_slice()
    );
}

#[test]
fn setup_candidate_and_home_resolver_follow_the_config_directory() {
    let guard = EnvGuard::new(&["XDG_CONFIG_HOME", "HOME"]);
    let xdg = tempfile::tempdir().unwrap();
    guard.set_path("XDG_CONFIG_HOME", Some(xdg.path()));
    let resolve = OPENCODE_SPEC
        .home_resolver
        .expect("file-copy home resolver");
    assert_eq!(resolve(), Some(xdg.path().join("opencode")));
    let setup = (OPENCODE_SPEC.setup_candidate.unwrap())().expect("setup candidate");
    assert_eq!(setup.profile, OPENCODE_SETUP_PROFILE);
    assert_eq!(setup.profile, "opencode");
    assert_eq!(setup.label, OPENCODE_SETUP_LABEL);
    assert_eq!(setup.label, "OpenCode");
    assert_eq!(setup.locator, xdg.path().join("opencode"));

    guard.set_path("XDG_CONFIG_HOME", None);
    guard.set_path("HOME", Some(xdg.path()));
    assert_eq!(resolve(), Some(xdg.path().join(".config").join("opencode")));
    guard.set_path("HOME", None);
    assert_eq!(resolve(), None);
    assert!((OPENCODE_SPEC.setup_candidate.unwrap())().is_none());
}

#[test]
fn version_marker_is_parsed_without_executing_the_plugin() {
    let version = env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION");
    assert_eq!(
        whalerein_hub_app_server::installer::parse_version_marker(
            &plugin_source(version),
            OPENCODE_VERSION_MARKER
        )
        .as_deref(),
        Some(version)
    );
    assert_eq!(
        whalerein_hub_app_server::installer::parse_version_marker(
            "// whalerein-plugin protocol=1 version=0.0.1 product=opencode\n",
            OPENCODE_VERSION_MARKER
        )
        .as_deref(),
        Some("0.0.1")
    );
    for invalid in [
        "",
        "// whalerein-plugin protocol=1\n",
        "import x from 'y'\n// whalerein-plugin version=0.1.0\n",
        "// whalerein-plugin version=not-semver\n",
        "// whalerein-plugins version=0.1.0\n",
    ] {
        assert_eq!(
            whalerein_hub_app_server::installer::parse_version_marker(
                invalid,
                OPENCODE_VERSION_MARKER
            ),
            None,
            "{invalid:?}"
        );
    }
    assert!(!env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION").is_empty());
    // A path probe never runs the fake binary.
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("opencode"), b"binary").unwrap();
    let _guard = EnvGuard::new(&["PATH"]);
    std::env::set_var("PATH", directory.path());
    assert!(executable_on_path("opencode"));
    assert!(!executable_on_path("opencode-not-there"));
}

#[test]
fn config_helper_binds_the_opencode_spec() {
    let fixture = Fixture::new();
    let config = config(&fixture.bundle);
    assert_eq!(config.spec.product, "opencode");
    assert_eq!(config.bundle_dir, fixture.bundle);
    assert!(config.bundle_cache.is_none());
    assert!(config.product_home.is_none());
    assert_eq!(config.product_bin, "opencode");
}

#[cfg(unix)]
#[tokio::test]
async fn setup_row_install_and_health_matrix_for_a_present_binary() {
    let fixture = Fixture::new();
    let env = EnvGuard::new(&[OPENCODE_BIN_ENV]);
    env.set_path(OPENCODE_BIN_ENV, Some(&fixture.binary));
    let adapter = fixture.adapter();

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.product, "opencode");
    assert_eq!(row.profile, OPENCODE_SETUP_PROFILE);
    assert_eq!(row.label, OPENCODE_SETUP_LABEL);
    assert_eq!(row.display_hint, OPENCODE_SETUP_LABEL);
    assert_eq!(row.agent_key, "");
    assert_eq!(row.registration_key, "opencode-setup");
    assert!(!row.live);
    assert!(row.instance_id.is_none());
    assert_eq!(row.endpoint.descriptor, "");
    assert!(!row.endpoint.fingerprint.is_empty());
    assert_eq!(row.locator.as_deref(), fixture.home.to_str());
    assert_eq!(row.install, InstallState::InstalledWithoutPlugin);

    let health = adapter.app_server_health(row).await.unwrap();
    assert_eq!(health.state, AppServerState::Missing);
    assert!(health.repairable);
    assert!(health.installed_version.is_none());
    assert!(health.running_version.is_none());
    assert_eq!(
        health.bundled_version,
        env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION")
    );
    assert!(health.detail.as_deref().unwrap().contains("OpenCode"));

    assert_eq!(
        adapter.install_candidate_plugin(row).await,
        InstallOutcome::Installed {
            restart_required: true
        }
    );
    assert!(fixture.installed().is_file());
    // The built `.mjs` artifact is installed as a `.js` module because the
    // OpenCode loader only discovers `.ts`/`.js` plugin files. Content (and the
    // embedded version marker) is byte-identical to the bundled artifact.
    assert_eq!(
        fixture
            .installed()
            .file_name()
            .and_then(|name| name.to_str()),
        Some(OPENCODE_INSTALLED_FILE)
    );
    assert!(fixture
        .installed()
        .extension()
        .is_some_and(|extension| extension == "js"));
    assert_eq!(
        std::fs::read(fixture.installed()).unwrap(),
        std::fs::read(fixture.bundle.join(OPENCODE_PLUGIN_FILE)).unwrap()
    );
    let contents = std::fs::read_to_string(fixture.installed()).unwrap();
    assert!(contents.starts_with(OPENCODE_VERSION_MARKER));
    assert_eq!(
        whalerein_hub_app_server::installer::parse_version_marker(
            &contents,
            OPENCODE_VERSION_MARKER
        )
        .as_deref(),
        Some(env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION"))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(fixture.installed())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        assert_eq!(
            std::fs::metadata(fixture.installed().parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert_eq!(
        adapter.install_candidate_plugin(row).await,
        InstallOutcome::AlreadyInstalled
    );

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows[0].install, InstallState::Installed);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Restart);
    assert_eq!(
        health.installed_version.as_deref(),
        Some(env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION"))
    );
    assert!(health.detail.as_deref().unwrap().contains("OpenCode"));
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.is_err());

    // A stale plugin file reports Update and a repair reinstalls the bundle.
    fixture.write_install("0.0.1");
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows[0].install, InstallState::InstalledWithoutPlugin);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Update);
    assert!(health.repairable);
    assert_eq!(health.installed_version.as_deref(), Some("0.0.1"));
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.unwrap());
    assert!(std::fs::read_to_string(fixture.installed())
        .unwrap()
        .contains(env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION")));

    // Uninstall removes exactly the plugin file and is idempotent.
    adapter
        .uninstall_plugin(OPENCODE_SETUP_PROFILE)
        .await
        .unwrap();
    assert!(!fixture.installed().exists());
    adapter
        .uninstall_plugin(OPENCODE_SETUP_PROFILE)
        .await
        .unwrap();
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Missing);
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.unwrap());

    // A missing bundled artifact fails with a product-named message.
    std::fs::remove_file(fixture.bundle.join(OPENCODE_PLUGIN_FILE)).unwrap();
    let rows = adapter.discover().await.unwrap();
    assert!(matches!(
        adapter.install_candidate_plugin(&rows[0]).await,
        InstallOutcome::Failed { detail } if detail.contains("OpenCode") && detail.contains("missing")
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn missing_binary_reports_unsupported_setup_row() {
    let fixture = Fixture::new();
    let missing = fixture.base.join("bin").join("not-installed");
    let env = EnvGuard::new(&[OPENCODE_BIN_ENV, OPENCODE_APP_ENV, "PATH", "HOME"]);
    env.set_path("HOME", Some(&fixture.base.join("fake-home")));
    env.set_path(OPENCODE_BIN_ENV, Some(&missing));
    env.set_path(OPENCODE_APP_ENV, Some(Path::new("")));
    let adapter = fixture.adapter();

    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].install, InstallState::NotInstalled);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Unsupported);
    assert!(!health.repairable);
    assert_eq!(
        health.detail.as_deref(),
        Some("OpenCode is not installed on this device.")
    );
    assert!(health.detail.as_deref().unwrap().contains("OpenCode"));
    assert_eq!(
        adapter.install_candidate_plugin(&rows[0]).await,
        InstallOutcome::Unsupported {
            detail: "OpenCode is not installed on this device.".into()
        }
    );
    assert!(adapter.apply_bundled_app_server(&rows[0]).await.is_err());

    // No env override and no binary on PATH also reports Unsupported.
    env.set_path(OPENCODE_BIN_ENV, None);
    let adapter = fixture.adapter();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows[0].install, InstallState::NotInstalled);

    // An empty override is ignored and falls back to the PATH probe.
    let empty = tempfile::tempdir().unwrap();
    env.set_path(OPENCODE_BIN_ENV, Some(Path::new("")));
    env.set_path("PATH", Some(empty.path()));
    let adapter = fixture.adapter();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows[0].install, InstallState::NotInstalled);

    // On macOS, an installed OpenCode.app bundle satisfies binary detection
    // even when `opencode` is not on PATH.
    #[cfg(target_os = "macos")]
    {
        let app = fixture.base.join("OpenCode.app");
        let bundled_cli = app.join("Contents").join("Resources").join("opencode-cli");
        std::fs::create_dir_all(bundled_cli.parent().unwrap()).unwrap();
        std::fs::write(&bundled_cli, b"#!/bin/sh\n").unwrap();
        env.set_path(OPENCODE_APP_ENV, Some(&app));
        let adapter = fixture.adapter();
        let rows = adapter.discover().await.unwrap();
        assert_eq!(rows[0].install, InstallState::InstalledWithoutPlugin);

        // Also cover the default (unset OPENCODE_APP_ENV) fallback path.
        let home_app_cli = fixture
            .base
            .join("fake-home")
            .join("Applications")
            .join("OpenCode.app")
            .join("Contents")
            .join("Resources")
            .join("opencode-cli");
        std::fs::create_dir_all(home_app_cli.parent().unwrap()).unwrap();
        std::fs::write(&home_app_cli, b"#!/bin/sh\n").unwrap();
        env.set_path("HOME", Some(&fixture.base.join("fake-home")));
        env.set_path(OPENCODE_APP_ENV, None);
        let adapter = fixture.adapter();
        let rows = adapter.discover().await.unwrap();
        assert_eq!(rows[0].install, InstallState::InstalledWithoutPlugin);
    }

    // Binary found on PATH satisfies detection when env overrides are unset.
    env.set_path(OPENCODE_BIN_ENV, None);
    env.set_path(OPENCODE_APP_ENV, Some(Path::new("")));
    env.set_path("PATH", Some(fixture.binary.parent().unwrap()));
    let adapter = fixture.adapter();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows[0].install, InstallState::InstalledWithoutPlugin);
}

#[cfg(unix)]
#[tokio::test]
async fn candidate_outside_the_adapter_home_is_rejected() {
    let fixture = Fixture::new();
    let env = EnvGuard::new(&[OPENCODE_BIN_ENV]);
    env.set_path(OPENCODE_BIN_ENV, Some(&fixture.binary));
    let adapter = fixture.adapter();
    let mut row = adapter.discover().await.unwrap().remove(0);

    row.locator = Some("/fixture/elsewhere".into());
    assert_eq!(
        adapter.install_candidate_plugin(&row).await,
        InstallOutcome::Failed {
            detail: "The OpenCode profile is unavailable.".into()
        }
    );
    assert_eq!(
        adapter.apply_bundled_app_server(&row).await,
        Err("The OpenCode profile is unavailable.".to_string())
    );
    assert!(adapter.app_server_health(&row).await.is_none());

    row.locator = None;
    assert_eq!(
        adapter.install_candidate_plugin(&row).await,
        InstallOutcome::Failed {
            detail: "The OpenCode profile is unavailable.".into()
        }
    );
    assert!(adapter.app_server_health(&row).await.is_none());

    row.locator = Some(fixture.home.to_string_lossy().into_owned());
    row.product = "other".into();
    assert!(matches!(
        adapter.install_candidate_plugin(&row).await,
        InstallOutcome::Failed { .. }
    ));
}

#[test]
fn platform_gate_is_explicit() {
    #[cfg(unix)]
    {
        assert!((OPENCODE_SPEC.platform_supported)());
    }
    #[cfg(not(unix))]
    {
        assert!(!(OPENCODE_SPEC.platform_supported)());
    }
}

#[cfg(not(unix))]
#[tokio::test]
async fn unsupported_platform_reports_an_unsupported_setup_row() {
    let fixture = Fixture::new();
    let env = EnvGuard::new(&[OPENCODE_BIN_ENV]);
    env.set_path(OPENCODE_BIN_ENV, Some(&fixture.binary));
    let adapter = fixture.adapter();
    let rows = adapter.discover().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].install, InstallState::Unsupported);
    let health = adapter.app_server_health(&rows[0]).await.unwrap();
    assert_eq!(health.state, AppServerState::Unsupported);
    assert_eq!(
        health.detail.as_deref(),
        Some("OpenCode is not supported on this platform.")
    );
    assert_eq!(
        adapter.install_candidate_plugin(&rows[0]).await,
        InstallOutcome::Unsupported {
            detail: "OpenCode is not supported on this platform.".into()
        }
    );
}
