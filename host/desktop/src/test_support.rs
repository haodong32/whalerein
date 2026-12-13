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
use crate::service::{Mode, ServiceConfig, ServiceRuntime};
use crate::state::AppState;

/// Serialize tests that mutate process environment variables.
pub(crate) fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Serialize tests that touch the shared OS keychain entry.
///
/// macOS serializes keychain access per process in practice, but concurrent
/// tests that create, read and delete the same service can still race on the
/// delete-between-clear-and-load window. Holding this lock for the whole test
/// keeps the assertions deterministic without changing product behaviour.
pub(crate) fn keychain_lock() -> std::sync::MutexGuard<'static, ()> {
    static KEYCHAIN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    KEYCHAIN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Probe the OS keychain with a bounded wait.
///
/// A headless full-suite run can reach a locked or prompting login keychain,
/// where the SecurityAgent dialog blocks the calling thread indefinitely. The
/// OS keychain is exercised when it answers promptly; otherwise the calling
/// test reports why it did not run instead of stalling the suite.
pub(crate) fn keychain_available() -> bool {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let account = format!("probe:{}", std::process::id());
        let available = keyring::Entry::new("com.whalerein.hub", &account)
            .and_then(|entry| {
                entry.set_secret(b"probe")?;
                entry.delete_credential()
            })
            .is_ok();
        let _ = sender.send(available);
    });
    receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap_or(false)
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
            error: None,
        });
    }
}

pub(crate) const INSTALLATION: &str = "test-installation";

/// Start a real Hub runtime and attach it to `app`.
///
/// The relay stays unconfigured, so no broker connection is attempted; the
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
    let runtime = Runtime::start_async(hub, identity, None, INSTALLATION, None).await;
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
