//! WhaleRein Hub native tray application.
//!
//! The tray owns the Rust Host service and small on-demand utility windows.
//! Closing a window releases its WebView; the Host and independently owned
//! agent processes keep running.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod auth;
mod codex_setup;
mod commands;
mod products;
mod runtime;
mod service;
mod state;
mod tray;
mod windows;

#[cfg(test)]
mod test_support;

use tauri::Manager;

/// Compose the plugins, managed state and command surface every runtime uses.
///
/// The single-instance guard is skipped when an isolated state directory is
/// requested (`WHALEREIN_HUB_STATE_DIR`), which also makes the composition
/// testable without opening a process-wide listener.
fn configure<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    let mut builder = builder;
    if single_instance_enabled() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
            let _ = windows::open(app, windows::WindowKind::Settings);
        }));
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_autostart::Builder::new()
                .args(["--autostart"])
                .build(),
        )
        .manage(state::AppState::new())
        .invoke_handler(tauri::generate_handler![
            commands::runtime_snapshot,
            commands::owner_snapshot,
            commands::owner_agent_incarnation,
            commands::disconnect_device,
            commands::revoke_device,
            commands::decide_pairing,
            commands::diagnostics_endpoint,
            commands::export_diagnostics,
            commands::open_logs_folder,
            commands::list_sources,
            commands::set_source_remote_enabled,
            commands::apply_dsh_app_server,
            commands::connect_codex,
            commands::restart_codex_client,
            commands::begin_standalone_pairing,
            commands::cancel_standalone_pairing,
            commands::pairing_status,
            commands::open_pairing_window,
            commands::close_window,
            commands::quit_hub,
            commands::service_settings,
            commands::open_external_url,
            commands::begin_cloud_sign_in,
            commands::cancel_cloud_sign_in,
            commands::sign_in_status,
            commands::sign_out_cloud,
            commands::retry_cloud,
            commands::switch_service_mode,
            commands::set_standalone_relay,
            commands::open_advanced_window,
            commands::confirm_native,
        ])
}

/// The single-instance guard is unnecessary when a dedicated state directory
/// isolates this process from the interactive Hub.
fn single_instance_enabled() -> bool {
    std::env::var_os("WHALEREIN_HUB_STATE_DIR").is_none()
}

/// Open the interactive Hub when this launch should show it.
fn launch_hub<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(), Box<dyn std::error::Error>> {
    let settings = app.state::<state::AppState>().service_settings();
    let autostart = std::env::args_os().any(|argument| argument == "--autostart");
    if should_open_at_launch(autostart, &settings.mode, settings.account_email.is_some()) {
        windows::open(app, windows::WindowKind::Settings)?;
    }
    Ok(())
}

/// Apply one Tauri run-loop event to the tray application.
fn handle_run_event<R: tauri::Runtime>(app: &tauri::AppHandle<R>, event: tauri::RunEvent) {
    match event {
        tauri::RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => {
            let _ = windows::open(app, windows::WindowKind::Settings);
        }
        tauri::RunEvent::Exit => {
            if let Some(state) = app.try_state::<state::AppState>() {
                state.shutdown();
            }
        }
        _ => {}
    }
}

fn main() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let application = configure(tauri::Builder::default())
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            state::initialize(app.handle())?;
            tray::install(app.handle())?;
            launch_hub(app.handle())?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("WhaleRein Hub failed to start");

    application.run(handle_run_event);
}

fn should_open_at_launch(autostart: bool, mode: &str, signed_in: bool) -> bool {
    !autostart && mode == "cloud" && !signed_in
}

#[cfg(test)]
mod harness_tests {
    use super::*;
    use crate::test_support::{env_lock, MockApp};

    #[test]
    fn configure_manages_hub_state_for_any_runtime() {
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", dir.path());
        let app = configure(tauri::test::mock_builder())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("configured mock application");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
        assert!(app.try_state::<state::AppState>().is_some());
        assert_eq!(
            app.state::<state::AppState>().service_settings().mode,
            "cloud"
        );
    }

    #[test]
    fn configure_installs_the_single_instance_guard_by_default() {
        let _guard = env_lock();
        let saved = std::env::var_os("WHALEREIN_HUB_STATE_DIR");
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        // The Linux plugin derives its D-Bus name from this identifier.
        context.config_mut().identifier = "com.whalerein.hub.tests".into();
        let built = configure(tauri::test::mock_builder()).build(context);
        match saved {
            Some(value) => std::env::set_var("WHALEREIN_HUB_STATE_DIR", value),
            None => std::env::remove_var("WHALEREIN_HUB_STATE_DIR"),
        }
        let app = built.expect("configured mock application");
        assert!(app.try_state::<state::AppState>().is_some());
    }

    #[test]
    fn single_instance_guard_follows_the_state_dir_override() {
        let _guard = env_lock();
        std::env::set_var("WHALEREIN_HUB_STATE_DIR", "/tmp/isolated-hub");
        assert!(!single_instance_enabled());
        std::env::remove_var("WHALEREIN_HUB_STATE_DIR");
        assert!(single_instance_enabled());
    }

    #[tokio::test]
    async fn exit_run_event_releases_the_runtime() {
        let app = MockApp::new();
        app.configure(crate::service::Mode::Standalone, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        assert!(state.runtime().is_ok());
        handle_run_event(&app.handle(), tauri::RunEvent::Exit);
        assert!(state.runtime().is_err());
        // Other run-loop events are ignored.
        handle_run_event(&app.handle(), tauri::RunEvent::Ready);
    }

    #[test]
    fn launch_hub_opens_settings_for_an_interactive_signed_out_cloud_start() {
        let app = MockApp::new();
        launch_hub(&app.handle()).expect("launch decision");
        assert!(app.handle().get_webview_window("settings").is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_interactive_signed_out_cloud_launch_opens_hub() {
        assert!(should_open_at_launch(false, "cloud", false));
        assert!(!should_open_at_launch(true, "cloud", false));
        assert!(!should_open_at_launch(false, "cloud", true));
        assert!(!should_open_at_launch(false, "standalone", false));
    }
}
