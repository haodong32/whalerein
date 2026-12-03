//! WhaleRein Hub native tray application.
//!
//! The tray owns the Rust Host service and small on-demand utility windows.
//! Closing a window releases its WebView; the Host and independently owned
//! agent processes keep running.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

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
    let application = tauri::Builder::default()
        .manage(state::AppState::new())
        .invoke_handler(tauri::generate_handler![
            commands::runtime_snapshot,
            commands::owner_snapshot,
            commands::owner_agent_incarnation,
            commands::disconnect_device,
            commands::revoke_device,
            commands::decide_pairing,
            commands::diagnostics_endpoint,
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
            commands::begin_cloud_recovery,
            commands::cloud_recovery_status,
            commands::open_settings_window,
            commands::open_pairing_window,
            commands::close_window,
            commands::quit_hub,
            commands::service_settings,
            commands::set_service_mode,
            commands::begin_cloud_enrollment,
            commands::cloud_enrollment_status,
            commands::restart_hub_app,
            commands::open_external_url,
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            state::initialize(app.handle())?;
            tray::install(app.handle())?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("WhaleRein Hub failed to start");

    application.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event {
            if let Some(state) = app_handle.try_state::<state::AppState>() {
                state.shutdown();
            }
        }
    });
}
