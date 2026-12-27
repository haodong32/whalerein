use super::*;

pub(crate) fn notify_changed<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let _ = app.emit("hub-state-changed", ());
}

#[tauri::command]
pub async fn quit_hub<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    quit_hub_with(app.clone(), state, |app| app.exit(0)).await
}

/// Shared quit path with an injectable process-exit step so the bounded
/// shutdown can be tested without tearing down the test runtime.
pub(crate) async fn quit_hub_with<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    exit: impl FnOnce(&tauri::AppHandle<R>),
) -> Result<(), CommandError> {
    let count = state
        .owner_view()
        .map(|owner| owner.clients.len())
        .unwrap_or_default();
    if let Some((title, message)) = quit_confirmation(count) {
        if !confirm(&app, title.into(), message).await? {
            return Ok(());
        }
    }
    state.shutdown_gracefully().await;
    exit(&app);
    Ok(())
}

/// Prompt text for an interactive quit, or `None` when no device is attached.
pub(crate) fn quit_confirmation(connected_devices: usize) -> Option<(&'static str, String)> {
    (connected_devices > 0).then(|| {
        (
            crate::build_info::quit_dialog_title(),
            device_impact(
                "Agent sharing will stop until Hub starts again.",
                connected_devices,
            ),
        )
    })
}

pub(crate) fn device_impact(message: &str, count: usize) -> String {
    match count {
        0 => message.into(),
        1 => format!("{message}\n\n1 connected device will be disconnected."),
        _ => format!("{message}\n\n{count} connected devices will be disconnected."),
    }
}

pub(crate) async fn confirm<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    title: String,
    message: String,
) -> Result<bool, String> {
    confirm_dialog(app, None, title, message).await
}

pub(crate) async fn confirm_dialog<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    parent: Option<&tauri::WebviewWindow<R>>,
    title: String,
    message: String,
) -> Result<bool, String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    let dialog = app
        .dialog()
        .message(message)
        .title(title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancel);
    let dialog = if let Some(window) = parent {
        dialog.parent(window)
    } else {
        dialog
    };
    dialog.show(move |accepted| {
        let _ = send.send(accepted);
    });
    receive
        .await
        .map_err(|_| "The confirmation could not be shown.".to_string())
}

#[tauri::command]
pub async fn confirm_native<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    window: tauri::WebviewWindow<R>,
    title: String,
    message: String,
) -> Result<bool, CommandError> {
    confirm_dialog(&app, Some(&window), title, message)
        .await
        .map_err(CommandError::from)
}

#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), CommandError> {
    let url = service::validate_external_url(&url)?;
    open_with_system(std::ffi::OsStr::new(&url)).map_err(CommandError::from)
}

pub(crate) fn open_with_system(target: &std::ffi::OsStr) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(target)
        .spawn()
        .map_err(|_| "The system could not open the requested item.".to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::standalone_app;

    #[tokio::test]
    async fn quit_without_devices_releases_the_runtime_without_a_prompt() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        let mut exited = false;
        quit_hub_with(app.handle(), state.clone(), |_| exited = true)
            .await
            .expect("quit");
        assert!(exited, "the injectable exit step runs after shutdown");
        assert!(state.runtime().is_err(), "the runtime was released");
    }

    #[test]
    fn external_url_open_rejects_unsafe_targets_before_spawning() {
        for unsafe_url in [
            "file:///etc/passwd",
            "http://localhost:8080/status",
            "https://user:pass@example.test/",
            "https://example.test:0/",
        ] {
            assert!(
                open_external_url(unsafe_url.to_string()).is_err(),
                "unsafe URL was accepted: {unsafe_url:?}"
            );
        }
    }
}
