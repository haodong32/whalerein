use super::*;

#[tauri::command]
pub fn decide_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    claim_id: String,
    approve: bool,
) -> Result<(), CommandError> {
    state.decide_owner_pairing(&claim_id, approve)?;
    notify_changed(&app);
    Ok(())
}

/// The loopback diagnostics endpoint. Advanced/diagnostics only: it is not part
/// of the canonical snapshot because a window never needs it to render status.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsEndpoint {
    pub endpoint: Option<String>,
}

#[tauri::command]
pub async fn begin_standalone_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<PairingView, CommandError> {
    let access = std::env::var("WHALEREIN_HUB_ACCESS")
        .ok()
        .map(|url| (url, std::env::var("WHALEREIN_HUB_HOST_ID").ok()));
    begin_pairing(app, state, access).await
}

pub(crate) async fn begin_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    access: Option<(String, Option<String>)>,
) -> Result<PairingView, CommandError> {
    let hub = state.hub()?;
    if !state.is_standalone_mode() {
        return Err("Standalone pairing requires Standalone mode".into());
    }
    if let Some((access_url, host_id)) = access {
        let runtime = state.runtime()?;
        runtime.router()?;
        let host_id = crate::runtime::resolve_host_id(host_id, &runtime.installation_id())
            .ok_or_else(|| "WHALEREIN_HUB_HOST_ID is required for Access pairing".to_string())?;
        let identity = state
            .identity()
            .ok_or_else(|| "the Host identity is unavailable".to_string())?;
        let invitation = whalerein_hub::transport::access::AccessClient::new(access_url)
            .create_pairing_invitation(&host_id, &identity)
            .await
            .map_err(|_| CommandError {
                code: "unavailable",
                message: "Access could not create the pairing invitation.".into(),
            })?;
        replace_pending_pairing(
            &state,
            Some(crate::state::PendingPairing {
                expires_at_unix_ms: invitation.expires_at_unix_ms,
                local_invitation_id: None,
            }),
        );
        notify_changed(&app);
        return Ok(PairingView {
            invitation: invitation.pairing_uri,
            fingerprint: identity.fingerprint(),
            expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
        });
    }
    let invitation =
        hub.create_pairing_invitation(Rights::FULL, std::time::Duration::from_secs(600))?;
    let value = format!(
        "whalerein://pair?invitation={}&secret={}",
        invitation.invitation_id,
        invitation.secret()
    );
    let fingerprint = state
        .identity()
        .ok_or_else(|| "the Host identity is unavailable".to_string())?
        .fingerprint();
    let view = PairingView {
        invitation: value,
        fingerprint,
        expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
    };
    replace_pending_pairing(
        &state,
        Some(crate::state::PendingPairing {
            expires_at_unix_ms: invitation.expires_at_unix_ms,
            local_invitation_id: Some(invitation.invitation_id),
        }),
    );
    notify_changed(&app);
    Ok(view)
}

fn replace_pending_pairing(state: &AppState, next: Option<crate::state::PendingPairing>) {
    let previous = {
        let mut pending = state
            .pending_pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::replace(&mut *pending, next)
    };
    if let Some(invitation_id) = previous.and_then(|pending| pending.local_invitation_id) {
        if let Ok(hub) = state.hub() {
            let _ = hub.cancel_pairing_invitation(&invitation_id);
        }
    }
}

#[tauri::command]
pub fn cancel_standalone_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    replace_pending_pairing(&state, None);
    notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn pairing_status(state: State<'_, AppState>) -> PairingStatus {
    let pending = state
        .pending_pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match pending.as_ref().map(|entry| entry.expires_at_unix_ms) {
        None => PairingStatus {
            state: "idle".to_string(),
            detail: None,
        },
        Some(expires_at) => {
            if expires_at <= whalerein_hub::util::now_unix_ms() {
                PairingStatus {
                    state: "expired".to_string(),
                    detail: Some("The invitation expired; create a new one.".to_string()),
                }
            } else {
                PairingStatus {
                    state: "waiting".to_string(),
                    detail: None,
                }
            }
        }
    }
}

#[tauri::command]
pub fn open_pairing_window<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<(), CommandError> {
    crate::windows::open(&app, crate::windows::WindowKind::Pairing).map_err(CommandError::from)
}

#[tauri::command]
pub fn close_window<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    label: String,
) -> Result<(), CommandError> {
    crate::windows::close(&app, &label).map_err(CommandError::from)
}
