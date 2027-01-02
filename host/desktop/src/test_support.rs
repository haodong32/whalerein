//! Shared harness for Hub unit tests.
//!
//! The tray app is mostly Tauri glue: its commands take an `AppHandle` or a
//! managed `AppState`. This module builds a headless Tauri application with
//! the real plugins, a temp state directory and an initialized Hub runtime so
//! that glue can be driven the way the WebViews drive it.

#[path = "../../../tests/fixtures/http.rs"]
pub(crate) mod http;

use std::path::PathBuf;
use std::sync::Arc;

use tauri::Manager;

use crate::runtime::Runtime;
use crate::runtime::ServiceSelection;
use crate::service::{Mode, ServiceConfig, ServiceRuntime, StandaloneServerConfig};
use crate::state::AppState;

/// Serialize tests that mutate process environment variables.
pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// First-line metadata marker of the bundled OpenCode plugin fixture.
///
/// The marker must carry the compiled bundle version, the same value the
/// adapter compares against when it classifies an installed file. A hard-coded
/// version drifts from `host/plugins/opencode-app-server/package.json` and
/// makes a freshly installed fixture look stale to the install-state checks.
pub(crate) fn opencode_plugin_source() -> String {
    format!(
        "// whalerein-plugin version={} protocol=1 \
         projection=whalerein/app-server/v1 product=opencode\n",
        (whalerein_hub_opencode::OPENCODE_SPEC.bundle_version)()
    )
}

#[test]
fn opencode_plugin_fixture_carries_the_compiled_bundle_version() {
    let source = opencode_plugin_source();
    let compiled = (whalerein_hub_opencode::OPENCODE_SPEC.bundle_version)();
    assert_eq!(
        whalerein_hub_app_server::installer::parse_version_marker(
            &source,
            whalerein_hub_opencode::spec::OPENCODE_VERSION_MARKER,
        )
        .as_deref(),
        Some(compiled),
        "the OpenCode fixture marker must carry the compiled bundle version",
    );
}

/// Serialize tests that touch the shared OS keychain entry.
///
/// macOS serializes keychain access per process in practice, but concurrent
/// tests that create, read and delete the same service can still race on the
/// delete-between-clear-and-load window. Holding this lock for the whole test
/// keeps the assertions deterministic without changing product behaviour.
///
/// Every caller is gated on macOS: Linux and Windows never take this lock, so
/// the helper must not exist there or `clippy -D warnings` reports dead code.
#[cfg(target_os = "macos")]
pub(crate) fn keychain_lock() -> std::sync::MutexGuard<'static, ()> {
    static KEYCHAIN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    KEYCHAIN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Headless Tauri application with the plugins the tray registers.
pub(crate) struct MockApp {
    pub(crate) app: tauri::App<tauri::test::MockRuntime>,
    dir: tempfile::TempDir,
}

impl MockApp {
    pub(crate) fn new() -> Self {
        // The Hub installs this in `main`; tests that build an AccountClient
        // need it before the first reqwest client is constructed.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().expect("temporary Hub state directory");
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_dialog::init())
            .plugin(tauri_plugin_autostart::init(
                tauri_plugin_autostart::MacosLauncher::LaunchAgent,
                Some(vec!["--autostart"]),
            ))
            .manage(AppState::new())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("headless Tauri application");
        Self { app, dir }
    }

    pub(crate) fn handle(&self) -> tauri::AppHandle<tauri::test::MockRuntime> {
        self.app.handle().clone()
    }

    pub(crate) fn state(&self) -> tauri::State<'_, AppState> {
        self.app.state::<AppState>()
    }

    /// Private state directory reserved for this application.
    pub(crate) fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// Service selection matching `state_dir`, with no signed-in account.
    pub(crate) fn configure(&self, mode: Mode, account: Option<crate::auth::Account>) {
        let data_dir = self.state_dir();
        std::fs::create_dir_all(&data_dir).expect("state directory");
        self.state().set_service_runtime(ServiceRuntime {
            data_dir,
            installation_id: INSTALLATION.to_string(),
            host_name: Some("Test Hub".to_string()),
            fingerprint: Some("test-fingerprint".to_string()),
            configured: ServiceConfig {
                mode,
                ..ServiceConfig::default()
            },
            account,
            enrolled: false,
            config_error: None,
            error: None,
        });
    }
}

pub(crate) const INSTALLATION: &str = "test-installation";

/// One self-hosted server profile pointing at `ws_url`.
///
/// The Access origin is derived from the WebSocket endpoint by swapping the
/// scheme; the authority id is the exact digest Access derives from that origin.
/// The relay credential is a fixed test-only value.
pub(crate) fn standalone_profile(ws_url: &str) -> StandaloneServerConfig {
    let parsed = whalerein_endpoint::parse_websocket_url_with_policy(
        ws_url,
        whalerein_endpoint::TransportSecurityPolicy::StandaloneFlexible,
    )
    .expect("valid test WebSocket endpoint");
    let secure = parsed.scheme() == "wss";
    let host = parsed.host_str().expect("test endpoint host").to_string();
    let port = parsed.port();
    let origin = match (secure, port) {
        (true, Some(port)) => format!("https://{host}:{port}"),
        (true, None) => format!("https://{host}"),
        (false, Some(port)) => format!("http://{host}:{port}"),
        (false, None) => format!("http://{host}"),
    };
    StandaloneServerConfig {
        access_origin: origin.clone(),
        ws_url: ws_url.to_string(),
        host_id: INSTALLATION.to_string(),
        display_name: "Test Hub".to_string(),
        authority_id: whalerein_hub::authority::standalone_authority_id(&origin),
        relay_credential: "test-relay-credential".to_string(),
        ca_pem_path: None,
    }
}

/// The local unreachable profile every transport test used to spell as a relay
/// address.
pub(crate) fn local_profile() -> StandaloneServerConfig {
    standalone_profile("ws://127.0.0.1:1/v1/ws")
}

/// Persist `profile` and install its transport, as a successful enrollment does.
pub(crate) async fn connect_profile(
    app: &MockApp,
    profile: StandaloneServerConfig,
) -> Result<(), String> {
    app.state()
        .connect_standalone_server(app.handle(), profile, None)
        .await
}

/// Start a real Hub runtime and attach it to `app`.
///
/// The relay stays unconfigured, so no WebSocket connection is attempted; the
/// commands under test only need the Hub, the supervisor and the diagnostics
/// server.
pub(crate) async fn start_runtime(app: &MockApp) -> Arc<Runtime> {
    start_runtime_with_authority(app, true).await
}

/// Start a Hub runtime with no selected service authority.
pub(crate) async fn start_runtime_without_authority(app: &MockApp) -> Arc<Runtime> {
    start_runtime_with_authority(app, false).await
}

async fn start_runtime_with_authority(app: &MockApp, bind_authority: bool) -> Arc<Runtime> {
    let hub = whalerein_hub::Hub::open(whalerein_hub::HubConfig::new(app.state_dir().join("host")))
        .expect("Hub state");
    if bind_authority {
        hub.set_authority(
            whalerein_hub::AuthorityId::standalone(INSTALLATION).expect("authority"),
            whalerein_hub::ServiceMode::Standalone,
        )
        .expect("authority binding");
    }
    let identity = Arc::new(whalerein_hub::transport::crypto::HostIdentity::generate());
    // Mirror the persisted service selection the way `initialize_service`
    // does: a Cloud account present at launch is validating/enrolling until
    // its first sync settles.
    let settings = app.state().service_settings();
    let selection = match settings.mode.as_str() {
        "cloud" => ServiceSelection::cloud(settings.account_email.is_some()),
        _ => ServiceSelection::standalone(),
    };
    let runtime = Runtime::start_async(hub, identity, None, INSTALLATION, None, selection).await;
    app.state().set_runtime(Arc::clone(&runtime));
    runtime
}

/// Standalone app with a running Hub and a Standalone service selection.
pub(crate) async fn standalone_app() -> (MockApp, Arc<Runtime>) {
    let app = MockApp::new();
    app.configure(Mode::Standalone, None);
    let runtime = start_runtime(&app).await;
    (app, runtime)
}

/// Standalone app already bound to the local self-hosted test profile.
///
/// Runs on the Access-origin authority, like an enrolled Hub after a successful
/// enrollment, so owner actions that require a durable self-hosted authority
/// can be exercised without a live Access server.
pub(crate) async fn enrolled_standalone_app() -> (MockApp, Arc<Runtime>) {
    let app = MockApp::new();
    let profile = local_profile();
    let data_dir = app.state_dir();
    std::fs::create_dir_all(&data_dir).expect("state directory");
    app.state().set_service_runtime(ServiceRuntime {
        data_dir,
        installation_id: INSTALLATION.to_string(),
        host_name: Some("Test Hub".to_string()),
        fingerprint: Some("test-fingerprint".to_string()),
        configured: ServiceConfig {
            mode: Mode::Standalone,
            standalone: Some(profile.clone()),
            ..ServiceConfig::default()
        },
        account: None,
        enrolled: false,
        config_error: None,
        error: None,
    });
    let hub = whalerein_hub::Hub::open(whalerein_hub::HubConfig::new(app.state_dir().join("host")))
        .expect("Hub state");
    hub.set_authority(
        whalerein_hub::AuthorityId::standalone(&profile.authority_id).expect("authority"),
        whalerein_hub::ServiceMode::Standalone,
    )
    .expect("authority binding");
    let identity = Arc::new(whalerein_hub::transport::crypto::HostIdentity::generate());
    let runtime = Runtime::start_async(
        hub,
        identity,
        None,
        INSTALLATION,
        Some(&profile),
        ServiceSelection::standalone(),
    )
    .await;
    app.state().set_runtime(Arc::clone(&runtime));
    (app, runtime)
}
