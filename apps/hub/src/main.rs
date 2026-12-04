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

use tauri::Manager;

fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = tauri::Builder::default();
    if std::env::var_os("WHALEREIN_HUB_STATE_DIR").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _, _| {
            let _ = windows::open(app, windows::WindowKind::Settings);
        }));
    }
    let application = builder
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
            commands::refresh_sources,
            commands::set_source_remote_enabled,
            commands::set_checked,
            commands::attach_source,
            commands::install_dsh_app_server,
            commands::apply_dsh_app_server,
            commands::connect_codex,
            commands::restart_codex_client,
            commands::begin_standalone_pairing,
            commands::cancel_standalone_pairing,
            commands::pairing_status,
            commands::open_settings_window,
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
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            state::initialize(app.handle())?;
            tray::install(app.handle())?;
            let settings = app.state::<state::AppState>().service_settings();
            let autostart = std::env::args_os().any(|argument| argument == "--autostart");
            if should_open_at_launch(autostart, &settings.mode, settings.account_email.is_some()) {
                windows::open(app.handle(), windows::WindowKind::Settings)?;
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("WhaleRein Hub failed to start");

    application.run(|app_handle, event| match event {
        tauri::RunEvent::ExitRequested { api, code, .. } if code.is_none() => api.prevent_exit(),
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => {
            let _ = windows::open(app_handle, windows::WindowKind::Settings);
        }
        tauri::RunEvent::Exit => {
            if let Some(state) = app_handle.try_state::<state::AppState>() {
                state.shutdown();
            }
        }
        _ => {}
    });
}

fn should_open_at_launch(autostart: bool, mode: &str, signed_in: bool) -> bool {
    !autostart && mode == "cloud" && !signed_in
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
