use super::*;
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use tauri::Manager;
use whalerein_hub::transport::router::{PairingCompletionHook, StandalonePairingCompletion};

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
    let router = runtime.router().map_err(|_| CommandError {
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
    let fingerprint = identity.fingerprint();
    // Bind this mint to the Standalone selection validated above. A mode switch
    // or server rebind that already cleared the pairing epoch may still be
    // reconfiguring the runtime and updating the selection; installation
    // revalidates this selection under the service-operation guard.
    let Some(selection) = state.pairing_selection() else {
        return Err("Standalone pairing requires Standalone mode".into());
    };
    // The clear returns the epoch it advanced to, so two concurrent attempts
    // can never capture the same epoch and let the older mint overwrite the
    // newer invitation. It also invalidates the previously displayed
    // invitation's claim token before this mint awaits Access, so a QR that is
    // no longer on screen can never be redeemed while the new one is minted.
    let epoch = state.clear_pairing_invitation(Some(router.as_ref()));
    let invitation = whalerein_hub::transport::access::AccessClient::with_ca(access_origin, ca_pem)
        .create_pairing_invitation(&host_id, &identity)
        .await
        .map_err(|_| CommandError {
            code: "unavailable",
            message: "Access could not create the pairing invitation. Check that the self-hosted server is online and this computer is enrolled.".into(),
        })?;
    // Core verifies the Noise responder key against this out-of-band value; it
    // ignores the parameter for plaintext (http/ws) links and falls back to the
    // manual comparison there.
    let invitation_uri = format!("{}&fp={fingerprint}", invitation.pairing_uri);
    // The claim carries the lowercase hex SHA-256 of the Access invitation
    // token. Registering it binds Host admission to the QR currently displayed.
    let token_hash = pairing_token_hash(&invitation.token);
    if !state
        .install_pending_pairing(
            epoch,
            &selection,
            crate::state::PendingPairing {
                expires_at_unix_ms: invitation.expires_at_unix_ms,
                paired: None,
            },
        )
        .await
    {
        // A cancel, mode switch, sign-out or newer attempt superseded this one
        // while Access was replying; the stale invitation must not become
        // observable in the new selection.
        return Err(cancelled_invitation_error());
    }
    let hook = pairing_completion_hook(app.clone(), epoch);
    if !state.bind_pairing_invitation(epoch, &router, token_hash, hook) {
        // A cancel or close invalidated the attempt between the install and the
        // router bind. The invitation is already gone; report it as cancelled.
        return Err(cancelled_invitation_error());
    }
    notify_changed(&app);
    Ok(PairingView {
        invitation: invitation_uri,
        fingerprint,
        expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
    })
}

fn cancelled_invitation_error() -> CommandError {
    CommandError {
        code: "unavailable",
        message: "The pairing invitation was cancelled. Create a new invitation.".into(),
    }
}

/// Lowercase hex SHA-256 of the Access invitation token.
///
/// This is exactly the `token_hash` string Access forwards inside a pairing
/// claim, and the value the Host compares against the displayed invitation.
fn pairing_token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Owner-window completion hook for the invitation minted at `epoch`.
///
/// The Host calls it on the relay task that served FINISH, only after the claim
/// matched the registered single-use token. The epoch guard keeps a completion
/// that races a close, a cancel or a newer invitation from annotating the wrong
/// attempt; a recorded outcome emits the usual state-changed event so every
/// window updates without polling.
fn pairing_completion_hook<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    epoch: u64,
) -> PairingCompletionHook {
    Arc::new(move |completion: StandalonePairingCompletion| {
        let Some(state) = app.try_state::<AppState>() else {
            return;
        };
        let outcome = crate::state::PairedOutcome {
            display_name: completion.display_name,
        };
        if state.record_paired_outcome_for_epoch(epoch, outcome) {
            notify_changed(&app);
        }
    })
}

/// Invalidate the invitation currently displayed in the Pairing window.
///
/// Closing, cancelling or destroying the window runs this before the window is
/// gone, so no claim for the dismissed invitation can be auto-approved
/// afterwards. The completion hook itself stays installed: its epoch guard
/// makes a late completion inert while the Host keeps the owner-window
/// admission policy.
pub(crate) fn clear_pairing_invitation<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let router = state
        .runtime()
        .ok()
        .and_then(|runtime| runtime.router().ok());
    state.clear_pairing_invitation(router.as_deref());
}

#[tauri::command]
pub fn cancel_standalone_pairing<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
) -> Result<(), CommandError> {
    clear_pairing_invitation(&app);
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
    // A claim the Host admitted is terminal: it outlives the invitation deadline
    // so the window can report the pairing even if the device commits at the
    // expiry boundary.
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
    let name = outcome.display_name.trim();
    if name.is_empty() {
        "Paired with this device.".to_string()
    } else {
        format!("Paired with {name}.")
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
    // The Pairing window is the only proof of consent for auto-approval, so
    // invalidate its invitation before the WebView (and any chance to cancel)
    // disappears.
    if label == crate::windows::PAIRING_WINDOW_LABEL {
        clear_pairing_invitation(&app);
    }
    crate::windows::close(&app, &label).map_err(CommandError::from)
}
