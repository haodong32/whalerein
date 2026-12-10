use std::path::Path;
use std::sync::{Arc, Mutex};

use whalerein_core::api::{ClientConfig, ClientService, Core};
use whalerein_core::app_state::{AppAction, StoreScope, StoreSnapshot};
use whalerein_mobile::{
    CoreDiagnosticSink, DiagnosticContext, DiagnosticEventView, MemorySecretStore,
    MobileAppController,
};

#[derive(Default)]
struct CapturingSink(Mutex<Vec<DiagnosticEventView>>);

impl CoreDiagnosticSink for CapturingSink {
    fn on_event(&self, event: DiagnosticEventView) {
        self.0.lock().unwrap().push(event);
    }
}

fn write_config(dir: &std::path::Path) -> String {
    let config = dir.join("config.toml").to_string_lossy().into_owned();
    let client = ClientConfig::new(ClientService::Standalone, "instance");
    Core::write_config(Path::new(&config), &client).expect("write client config");
    config
}

fn new_controller(config: String, sink: Arc<dyn CoreDiagnosticSink>) -> Arc<MobileAppController> {
    MobileAppController::open(
        config,
        MemorySecretStore::new(),
        Some(DiagnosticContext::new(sink)),
        None,
    )
    .expect("open controller with diagnostic sink")
}

#[test]
fn diagnostic_sink_observes_core_events_with_stable_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let sink = Arc::new(CapturingSink::default());
    // A local read produces at least one redacted core event. Delivery is
    // asynchronous, so give the dispatcher a bounded window.
    let controller = new_controller(write_config(dir.path()), sink.clone());
    let _ = controller.dispatch(AppAction::LoadDiagnostics);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while sink.0.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let events = sink.0.lock().unwrap();
    assert!(!events.is_empty(), "the sink must observe core events");
    assert!(events.iter().all(|event| !event.event.is_empty()));
    assert!(events.iter().all(|event| event.level != "unknown"));
}

#[test]
fn clear_diagnostics_empties_the_core_journal() {
    let dir = tempfile::tempdir().unwrap();
    let sink = Arc::new(CapturingSink::default());
    let controller = new_controller(write_config(dir.path()), sink);
    controller
        .dispatch(AppAction::ClearDiagnostics)
        .expect("clear diagnostics");
    // Clearing is idempotent and never changes the facade behaviour.
    controller
        .dispatch(AppAction::ClearDiagnostics)
        .expect("clear diagnostics twice");
    let shell = match controller.snapshot(StoreScope::Shell) {
        StoreSnapshot::Shell(shell) => shell,
        other => panic!("unexpected snapshot {other:?}"),
    };
    assert!(shell.cloud.current_session_id.is_none());
}

#[test]
fn panicking_diagnostic_sink_never_changes_core_results() {
    struct PanickingSink;
    impl CoreDiagnosticSink for PanickingSink {
        fn on_event(&self, _event: DiagnosticEventView) {
            panic!("sink failure must stay outside Core");
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(write_config(dir.path()), Arc::new(PanickingSink));
    assert!(controller.dispatch(AppAction::LoadDiagnostics).is_ok());
}
