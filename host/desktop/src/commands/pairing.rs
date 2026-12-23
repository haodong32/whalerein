use super::*;
use std::collections::BTreeSet;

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
    begin_pairing(app, state, None).await
}

/// Mint one Access-issued Standalone pairing invitation.
///
/// The self-hosted server profile is the only source of the Access origin, the
/// Host id and the deployment CA; no process environment is consulted. `access`
/// exists only so tests can point the invitation request at a fake Access
/// server without replacing the persisted profile.
pub(crate) async fn begin_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    access: Option<(String, Option<String>)>,
) -> Result<PairingView, CommandError> {
    state.hub()?;
    if !state.is_standalone_mode() {
        return Err("Standalone pairing requires Standalone mode".into());
    }
    let runtime = state.runtime()?;
    // The invitation is only redeemable over the live relay: a Hub whose
    // transport has not composed yet would show a QR that no device can finish.
    runtime.router().map_err(|_| CommandError {
        code: "unavailable",
        message: "The self-hosted relay is not connected. Check the server address in Settings, then try again.".into(),
    })?;
    let (access_origin, host_override, ca_pem) = match access {
        // Tests point the request at a fake Access server without replacing the
        // persisted profile.
        Some((origin, host)) => (origin, host, None),
        None => {
            let Some(server) = state.service_settings().standalone else {
                return Err(CommandError {
                    code: "unavailable",
                    message: "Connect a self-hosted server before pairing a device. Choose Connect self-hosted server in Settings and paste the enrollment code from your server.".into(),
                });
            };
            (
                server.access_origin,
                Some(server.host_id),
                state.standalone_ca()?,
            )
        }
    };
    let host_id = crate::runtime::resolve_host_id(host_override, &runtime.installation_id())
        .ok_or_else(|| {
            "The self-hosted Host id is not a routable Host id for Access pairing".to_string()
        })?;
    let identity = state
        .identity()
        .ok_or_else(|| "the Host identity is unavailable".to_string())?;
    // Bind this mint to the Standalone selection validated above. A mode switch
    // or server rebind that already cleared the pairing epoch may still be
    // reconfiguring the runtime and updating the selection; installation
    // revalidates this selection under the service-operation guard.
    let Some(selection) = state.pairing_selection() else {
        return Err("Standalone pairing requires Standalone mode".into());
    };
    // The clear returns the epoch it advanced to, so two concurrent attempts
    // can never capture the same epoch and let the older mint overwrite the
    // newer invitation.
    let epoch = state.clear_pending_pairing();
    let invitation = whalerein_hub::transport::access::AccessClient::with_ca(access_origin, ca_pem)
        .create_pairing_invitation(&host_id, &identity)
        .await
        .map_err(|_| CommandError {
            code: "unavailable",
            message: "Access could not create the pairing invitation. Check that the self-hosted server is online and this computer is enrolled.".into(),
        })?;
    // Capture the claims that already existed when this invitation was minted.
    // The device cannot have scanned the new invitation yet, so any claim
    // visible now predates it and must not terminate the new attempt. A claim
    // that appears after this snapshot is the only kind that can belong to the
    // new invitation (event-ordering guard; see `PendingPairing`).
    let pre_mint_claim_ids = pending_claim_ids(state.inner());
    if !state
        .install_pending_pairing(
            epoch,
            &selection,
            crate::state::PendingPairing {
                expires_at_unix_ms: invitation.expires_at_unix_ms,
                paired: None,
                pre_mint_claim_ids,
            },
        )
        .await
    {
        // A cancel, mode switch, sign-out or newer attempt superseded this one
        // while Access was replying; the stale invitation must not become
        // observable in the new selection.
        return Err(CommandError {
            code: "unavailable",
            message: "The pairing invitation was cancelled. Create a new invitation.".into(),
        });
    }
    notify_changed(&app);
    Ok(PairingView {
        invitation: invitation.pairing_uri,
        fingerprint: identity.fingerprint(),
        expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
    })
}

fn pending_claim_ids(state: &AppState) -> BTreeSet<String> {
    state
        .owner_view()
        .map(|snapshot| {
            snapshot
                .pairing_requests
                .iter()
                .map(|request| request.claim_id.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[tauri::command]
pub fn cancel_standalone_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    state.clear_pending_pairing();
    notify_changed(&app);
    Ok(())
}

#[tauri::command]
pub fn pairing_status(state: State<'_, AppState>) -> PairingStatus {
    let pending = state
        .pending_pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(entry) = pending.as_ref() else {
        return PairingStatus {
            state: "idle".to_string(),
            detail: None,
        };
    };
    // A committed owner approval is terminal: it outlives the invitation
    // deadline so the window can report the pairing even if the device commits
    // at the expiry boundary.
    if let Some(paired) = &entry.paired {
        return PairingStatus {
            state: "paired".to_string(),
            detail: Some(paired_detail(paired)),
        };
    }
    if entry.expires_at_unix_ms <= whalerein_hub::util::now_unix_ms() {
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

fn paired_detail(outcome: &crate::state::PairedOutcome) -> String {
    let name = outcome
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    match (name, outcome.device_id.as_deref()) {
        (Some(name), _) => format!("The Host activated access for {name}."),
        (None, Some(device_id)) => format!("The Host activated access for device {device_id}."),
        (None, None) => "The Host activated access for the device.".to_string(),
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
