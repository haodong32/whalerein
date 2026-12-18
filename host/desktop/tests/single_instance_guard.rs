//! The default launch composes the single-instance guard.
//!
//! This test lives in its own binary because the guard installs a process-wide
//! listener and may end the process when an instance already exists; keeping it
//! alone preserves every sibling application case.

use whalerein_hub_app::configure;
use whalerein_hub_app::state_installed;

#[test]
fn configure_installs_the_single_instance_guard_by_default() {
    let saved = std::env::var_os("WHALEREIN_HUB_STATE_DIR");
    std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
    // A per-process identifier cannot collide with a stale or concurrent
    // instance, which would make the guard end this process before it reports.
    // Linux derives a D-Bus well-known name from it, and a name element may not
    // start with a digit, so the pid carries a letter prefix.
    let identifier = format!("com.whalerein.hub.tests.p{}", std::process::id());
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    // The plugin derives its listener name from this identifier.
    context.config_mut().identifier = identifier.clone();
    let built = configure(tauri::test::mock_builder()).build(context);
    match saved {
        Some(value) => std::env::set_var("WHALEREIN_HUB_STATE_DIR", value),
        None => std::env::remove_var("WHALEREIN_HUB_STATE_DIR"),
    }
    let app = built.expect("configured mock application");
    assert!(state_installed(&app));
    drop(app);
    // The guard leaves its listener socket behind; remove it so a reused pid
    // cannot present a stale instance to a later run.
    #[cfg(unix)]
    let _ = std::fs::remove_file(format!("/tmp/{}_si.sock", identifier.replace('.', "_")));
}
