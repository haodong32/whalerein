//! WhaleRein Hub native tray application.
//!
//! The tray owns the Rust Host service and small on-demand utility windows.
//! Closing a window releases its WebView; the Host and independently owned
//! agent processes keep running.

mod auth;
mod build_info;
mod commands;
mod gui_path;
mod notifications;
mod products;
mod runtime;
mod service;
mod sleep_guard;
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
#[doc(hidden)]
pub fn configure<R: tauri::Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    let mut builder = builder;
    if single_instance_enabled() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _| {
            handle_second_instance(app, &args);
        }));
    }
    if let Some(app_name) = build_info::autostart_app_name() {
        builder = builder.plugin(
            tauri_plugin_autostart::Builder::new()
                .app_name(app_name)
                .args(["--autostart"])
                .build(),
        );
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(state::AppState::new())
        .invoke_handler(tauri::generate_handler![
            commands::runtime_snapshot,
            commands::owner_snapshot,
            commands::owner_agent_incarnation,
            commands::disconnect_device,
            commands::revoke_device,
            commands::diagnostics_endpoint,
            commands::export_diagnostics,
            commands::open_logs_folder,
            commands::list_sources,
            commands::set_source_remote_enabled,
            commands::apply_dsh_app_server,
            commands::apply_opencode_app_server,
            commands::reinstall_app_server,
            commands::uninstall_app_server,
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
            commands::parse_standalone_enroll_uri,
            commands::enroll_standalone_server,
            commands::update_standalone_display_name,
            commands::disconnect_standalone_server,
            commands::open_advanced_window,
            commands::confirm_native,
        ])
}

/// Whether the composed application installed the tray state.
///
/// Exposed for the integration tests that must run the single-instance guard in
/// its own process, so the guard cannot end the shared unit-test binary.
#[doc(hidden)]
pub fn state_installed<R: tauri::Runtime>(app: &tauri::App<R>) -> bool {
    app.try_state::<state::AppState>().is_some()
}

/// The single-instance guard is unnecessary when a dedicated state directory
/// isolates this process from the interactive Hub.
#[doc(hidden)]
pub fn single_instance_enabled() -> bool {
    std::env::var_os("WHALEREIN_HUB_STATE_DIR").is_none()
}

/// Open the interactive Hub when this launch should show it.
fn launch_hub<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(), Box<dyn std::error::Error>> {
    let settings = app.state::<state::AppState>().service_settings();
    let autostart = std::env::args_os().any(|argument| argument == "--autostart");
    if should_open_at_launch(
        autostart,
        &settings.mode,
        settings.account_email.is_some(),
        settings.error.is_some(),
    ) {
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
            notifications::route_reopen(app);
        }
        tauri::RunEvent::Exit => {
            if let Some(state) = app.try_state::<state::AppState>() {
                state.shutdown();
            }
        }
        _ => {}
    }
}

pub fn run() {
    gui_path::hydrate();
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let application = configure(tauri::Builder::default())
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            state::initialize(app.handle())?;
            notifications::install(app.handle());
            tray::install(app.handle())?;
            launch_hub(app.handle())?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("WhaleRein Hub failed to start");

    application.run(handle_run_event);
}

fn should_open_at_launch(
    autostart: bool,
    mode: &str,
    signed_in: bool,
    startup_error: bool,
) -> bool {
    !autostart && (startup_error || (mode == "cloud" && !signed_in))
}

/// A second launch only raises Settings unless it is the silent login-item
/// launch. `--autostart` must never pop or focus a window, even when another
/// Hub instance is already running and receives the forwarded arguments.
fn second_instance_opens_settings(args: &[String]) -> bool {
    !args.iter().any(|argument| argument == "--autostart")
}

/// Single-instance callback body, separated from the Tauri closure so the
/// forwarded-argument decision can be tested without opening the OS socket.
fn handle_second_instance<R: tauri::Runtime>(app: &tauri::AppHandle<R>, args: &[String]) {
    if second_instance_opens_settings(args) {
        let _ = windows::open(app, windows::WindowKind::Settings);
    }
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

    #[test]
    fn launch_hub_opens_settings_for_an_interactive_startup_failure() {
        let app = MockApp::new();
        app.configure(crate::service::Mode::Standalone, None);
        app.state()
            .set_startup_error("the Hub could not start: stored installation id is empty");
        launch_hub(&app.handle()).expect("launch decision");
        assert!(
            app.handle().get_webview_window("settings").is_some(),
            "an interactive startup failure must open the window that explains it"
        );
    }

    #[test]
    fn second_instance_autostart_stays_silent_while_normal_relaunch_opens_settings() {
        let app = MockApp::new();
        let handle = app.handle();
        handle_second_instance(
            &handle,
            &["whalerein-hub-app".to_string(), "--autostart".to_string()],
        );
        assert!(
            handle.get_webview_window("settings").is_none(),
            "a second launch carrying --autostart must not pop Settings"
        );
        handle_second_instance(&handle, &["whalerein-hub-app".to_string()]);
        assert!(
            handle.get_webview_window("settings").is_some(),
            "a normal second launch still opens Settings"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_interactive_signed_out_cloud_launch_opens_hub() {
        assert!(should_open_at_launch(false, "cloud", false, false));
        assert!(!should_open_at_launch(true, "cloud", false, false));
        assert!(!should_open_at_launch(false, "cloud", true, false));
        assert!(!should_open_at_launch(false, "standalone", false, false));
    }

    #[test]
    fn interactive_startup_failures_open_settings_but_autostart_stays_in_the_tray() {
        for (mode, signed_in) in [("cloud", true), ("standalone", false), ("cloud", false)] {
            assert!(
                should_open_at_launch(false, mode, signed_in, true),
                "{mode} signed_in={signed_in} with a startup error must show Settings"
            );
            assert!(
                !should_open_at_launch(true, mode, signed_in, true),
                "autostart must never pop a window"
            );
        }
    }

    #[test]
    fn second_instance_opens_settings_unless_the_launch_is_autostart() {
        assert!(!second_instance_opens_settings(&[
            "whalerein-hub-app".to_string(),
            "--autostart".to_string()
        ]));
        assert!(second_instance_opens_settings(&[
            "whalerein-hub-app".to_string()
        ]));
        assert!(second_instance_opens_settings(&[
            "whalerein-hub-app".to_string(),
            "--unknown".to_string()
        ]));
    }
}
