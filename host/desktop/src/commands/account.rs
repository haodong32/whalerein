use super::*;

#[tauri::command]
pub fn service_settings(state: State<'_, AppState>) -> service::ServiceSettings {
    state.service_settings()
}

#[tauri::command]
pub async fn switch_service_mode<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    mode: String,
    cloud_environment: String,
) -> Result<service::ServiceSettings, CommandError> {
    state
        .switch_service_mode(app, &mode, &cloud_environment)
        .await
        .map_err(CommandError::from)
}

/// Deprecated: a `host:port` relay address is no longer a supported way to
/// connect a self-hosted server.
///
/// The command stays registered so an older bridge bundle fails with an
/// actionable message instead of a missing-command error. The window no longer
/// renders an editable relay field; the enrollment code is the only entry point.
#[tauri::command]
pub fn set_standalone_relay(address: String) -> Result<service::ServiceSettings, CommandError> {
    let _ = address;
    Err(CommandError {
        code: "unsupported",
        message: "Relay addresses are no longer supported. Re-enroll this Hub with a new enrollment code from your self-hosted server.".into(),
    })
}

#[tauri::command]
pub async fn begin_cloud_sign_in<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<service::SignInView, CommandError> {
    state.begin_cloud_sign_in(app, true).await?;
    Ok(state.sign_in_status())
}

#[tauri::command]
pub fn cancel_cloud_sign_in<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> service::SignInView {
    state.cancel_cloud_sign_in();
    notify_changed(&app);
    state.sign_in_status()
}

#[tauri::command]
pub fn sign_in_status(state: State<'_, AppState>) -> service::SignInView {
    state.sign_in_status()
}

#[tauri::command]
pub async fn sign_out_cloud<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    if let Some((message, title)) = sign_out_notice(state.sign_out_cloud(app.clone()).await?) {
        app.dialog()
            .message(message)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .show(|_| {});
    }
    Ok(())
}

/// Warning shown when the local sign-out could not be confirmed remotely.
pub(crate) fn sign_out_notice(remote_disabled: bool) -> Option<(&'static str, &'static str)> {
    (!remote_disabled).then_some((
        "You signed out on this computer. WhaleRein Cloud could not confirm that the Host was disabled.",
        "Cloud Host status",
    ))
}

#[tauri::command]
pub async fn retry_cloud<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    state.retry_cloud(app).await.map_err(CommandError::from)
}

#[tauri::command]
pub fn open_advanced_window<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<(), CommandError> {
    crate::windows::open(&app, crate::windows::WindowKind::Advanced).map_err(CommandError::from)
}
