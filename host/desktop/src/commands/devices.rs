use super::*;

#[tauri::command]
pub fn disconnect_device<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    device_id: String,
) -> Result<(), CommandError> {
    state.disconnect_owner_device(&device_id)?;
    notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn revoke_device<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    device_id: String,
) -> Result<(), CommandError> {
    state.revoke_owner_device(&device_id)?;
    notify_changed(&app);
    Ok(())
}
