use super::*;

#[tauri::command]
pub fn diagnostics_endpoint(
    state: State<'_, AppState>,
) -> Result<DiagnosticsEndpoint, CommandError> {
    Ok(DiagnosticsEndpoint {
        endpoint: state.diagnostics_endpoint()?,
    })
}

const DIAGNOSTICS_FILE_NAME: &str = "whalerein-hub-diagnostics.json";

/// Render the diagnostics document the save dialog writes.
pub(crate) fn diagnostics_document(state: &AppState) -> Result<Vec<u8>, CommandError> {
    let snapshot = state.runtime_snapshot()?;
    serde_json::to_vec_pretty(&snapshot)
        .map_err(|_| "Could not prepare Hub diagnostics.".to_string().into())
}

/// Persist a prepared diagnostics document.
pub(crate) fn save_diagnostics(path: &std::path::Path, bytes: &[u8]) -> Result<(), CommandError> {
    std::fs::write(path, bytes).map_err(|_| "Could not save Hub diagnostics.".to_string().into())
}

#[tauri::command]
pub async fn export_diagnostics<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    state: State<'_, AppState>,
) -> Result<bool, CommandError> {
    let (send, receive) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_parent(&window)
        .set_file_name(DIAGNOSTICS_FILE_NAME)
        .add_filter("JSON", &["json"])
        .save_file(move |file| {
            let _ = send.send(file);
        });
    let file = receive
        .await
        .map_err(|_| "Could not open the save dialog.".to_string())?;
    let Some(file) = file else { return Ok(false) };
    let path = file
        .into_path()
        .map_err(|_| "Choose a local file.".to_string())?;
    let bytes = diagnostics_document(state.inner())?;
    save_diagnostics(&path, &bytes)?;
    Ok(true)
}

pub(crate) fn logs_directory(state: &AppState) -> Result<std::path::PathBuf, CommandError> {
    // Open Logs Folder is a diagnostic fallback while the runtime is absent
    // (damaged identity, unusable state directory or a failed Hub open), so
    // resolve `<data_dir>/host/logs` from the startup-recorded directory
    // instead of requiring a live Hub runtime.
    let Some(directory) = state.logs_dir() else {
        return Err("The Hub logs folder is unavailable.".into());
    };
    if !directory.is_dir() {
        return Err("The Hub logs folder is unavailable.".into());
    }
    Ok(directory)
}

#[tauri::command]
pub fn open_logs_folder(state: State<'_, AppState>) -> Result<(), CommandError> {
    let directory = logs_directory(state.inner())?;
    open_with_system(directory.as_os_str()).map_err(CommandError::from)
}
