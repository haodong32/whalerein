//! Typed command interface between the tray WebViews and the Host service.

use serde::Serialize;
use tauri::{Manager, State};
use whalerein_hub::{Availability, InstallState, Rights};

use crate::service;
use crate::state::AppState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStatus {
    pub mode: Option<String>,
    pub authority_label: Option<String>,
    pub enrolled: bool,
    pub protocol_version: u32,
    pub version: String,
    pub available: bool,
    pub cloud_environment: Option<String>,
    pub configured_mode: Option<String>,
    pub restart_required: bool,
    pub error: Option<String>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SourceRow {
    pub registration: String,
    pub product: String,
    pub label: String,
    /// DSH profile name for a plugin install action; absent for other products.
    pub profile: Option<String>,
    pub install: String,
    pub live: bool,
    /// Registered with this Hub authority. Discovery alone is never attached.
    pub attached: bool,
    pub checked: bool,
    pub availability: String,
    pub capabilities: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingView {
    pub invitation: String,
    pub fingerprint: String,
    pub expires_at_unix_ms: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingStatus {
    pub state: String,
    pub detail: Option<String>,
}

fn availability(value: Availability) -> &'static str {
    match value {
        Availability::Online => "online",
        Availability::Offline => "offline",
        Availability::Stale => "stale",
    }
}

fn install_state(value: &InstallState) -> &'static str {
    match value {
        InstallState::Installed => "installed",
        InstallState::InstalledWithoutPlugin => "installedWithoutPlugin",
        InstallState::NotInstalled => "notInstalled",
        InstallState::Unsupported => "unsupported",
    }
}

fn dsh_profile(label: &str) -> Option<String> {
    let rest = label.strip_prefix("DSH · ")?;
    let profile = rest.split(" · ").next()?.trim();
    if profile.is_empty() {
        None
    } else {
        Some(profile.to_string())
    }
}

fn mode_label(mode: whalerein_hub::ServiceMode) -> &'static str {
    match mode {
        whalerein_hub::ServiceMode::Cloud => "cloud",
        whalerein_hub::ServiceMode::Standalone => "standalone",
    }
}

#[tauri::command]
pub fn hub_status(state: State<'_, AppState>) -> HubStatus {
    let status = state.service_status();
    let settings = state.service_settings();
    HubStatus {
        mode: status.mode.map(mode_label).map(str::to_string),
        authority_label: status.authority.clone(),
        enrolled: status.enrolled,
        protocol_version: status.protocol_version,
        version: env!("CARGO_PKG_VERSION").to_string(),
        available: state.hub().is_ok(),
        cloud_environment: Some(settings.cloud_environment),
        configured_mode: Some(settings.configured_mode),
        restart_required: settings.restart_required,
        error: state.startup_error().or(settings.error),
    }
}

#[tauri::command]
pub async fn list_sources(state: State<'_, AppState>) -> Result<Vec<SourceRow>, String> {
    let hub = state.hub()?;
    let discovered = hub.discover().await.map_err(|error| error.to_string())?;

    // Discovery is read-only. A live candidate is registered only when the
    // owner explicitly clicks Attach, which then verifies its identity.
    let catalog = hub.owner_catalog().map_err(|error| error.to_string())?;
    let mut rows: Vec<SourceRow> = Vec::new();
    for instance in &catalog {
        let install = discovered
            .iter()
            .find(|source| {
                source.product_key == instance.product_key
                    && source.candidate.label == instance.label
            })
            .map(|source| install_state(&source.candidate.install))
            .unwrap_or("installed");
        rows.push(SourceRow {
            registration: instance.public_id.clone(),
            product: instance.product_key.clone(),
            label: instance.label.clone(),
            profile: if instance.product_key == "dsh" {
                dsh_profile(&instance.label)
            } else {
                None
            },
            install: install.to_string(),
            live: instance.connected,
            attached: true,
            checked: instance.checked,
            availability: availability(instance.availability).to_string(),
            capabilities: instance.capabilities.clone(),
        });
    }

    // Installed sources that are not registered yet stay visible so the owner
    // can attach them explicitly. They are never silently checked.
    for source in &discovered {
        let already = rows
            .iter()
            .any(|row| row.product == source.product_key && row.label == source.candidate.label);
        if !already {
            rows.push(SourceRow {
                registration: source.candidate.registration_key.clone(),
                product: source.product_key.clone(),
                label: source.candidate.label.clone(),
                profile: if source.product_key == "dsh" {
                    dsh_profile(&source.candidate.label)
                } else {
                    None
                },
                install: install_state(&source.candidate.install).to_string(),
                live: source.candidate.live,
                attached: false,
                checked: false,
                availability: if source.candidate.live {
                    "online".to_string()
                } else {
                    "offline".to_string()
                },
                capabilities: Vec::new(),
            });
        }
    }

    {
        let mut cache = state
            .discovery
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *cache = discovered
            .into_iter()
            .map(|source| crate::state::Discovered { source })
            .collect();
    }

    rows.sort_by(|left, right| {
        left.product
            .cmp(&right.product)
            .then_with(|| left.label.cmp(&right.label))
    });
    Ok(rows)
}

#[tauri::command]
pub async fn refresh_sources(state: State<'_, AppState>) -> Result<Vec<SourceRow>, String> {
    list_sources(state).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DshInstallView {
    pub state: String,
    pub detail: Option<String>,
    pub restart_required: bool,
}

/// Install the bundled DSH bridge into one profile. This mutates only the
/// user's DSH profile through its own plugin manager; it never starts or stops
/// a DSH process. A running profile must be restarted by the owner afterward.
#[tauri::command]
pub async fn install_dsh_plugin(
    state: State<'_, AppState>,
    profile: String,
) -> Result<DshInstallView, String> {
    let dsh = state
        .dsh()
        .ok_or_else(|| "the DSH adapter is not available in this build".to_string())?;
    if profile.trim().is_empty() {
        return Err("a DSH profile is required".to_string());
    }
    let outcome = dsh.install_plugin(profile.trim()).await;
    match outcome {
        whalerein_hub_dsh::InstallOutcome::Installed { restart_required } => Ok(DshInstallView {
            state: "installed".to_string(),
            detail: Some(
                "Plugin installed. Restart this DSH profile, then Add or refresh sources."
                    .to_string(),
            ),
            restart_required,
        }),
        whalerein_hub_dsh::InstallOutcome::AlreadyInstalled => Ok(DshInstallView {
            state: "installed".to_string(),
            detail: Some("The plugin is already installed for this profile.".to_string()),
            restart_required: false,
        }),
        whalerein_hub_dsh::InstallOutcome::Unsupported { detail } => Ok(DshInstallView {
            state: "unsupported".to_string(),
            detail: Some(detail),
            restart_required: false,
        }),
        whalerein_hub_dsh::InstallOutcome::Failed { detail } => Err(detail),
    }
}

#[tauri::command]
pub fn set_checked(
    state: State<'_, AppState>,
    registration: String,
    checked: bool,
) -> Result<(), String> {
    let hub = state.hub()?;
    hub.set_checked(&registration, checked)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn attach_source(state: State<'_, AppState>, registration: String) -> Result<(), String> {
    let hub = state.hub()?;
    let candidate = {
        let cache = state
            .discovery
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache
            .iter()
            .find(|entry| entry.source.candidate.registration_key == registration)
            .map(|entry| entry.source.clone())
    };
    let Some(source) = candidate else {
        // Already registered under a public id.
        return Ok(());
    };
    hub.attach(&source)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn begin_standalone_pairing(state: State<'_, AppState>) -> Result<PairingView, String> {
    if let Ok(access_url) = std::env::var("WHALEREIN_HUB_ACCESS") {
        let host_id = std::env::var("WHALEREIN_HUB_HOST_ID")
            .map_err(|_| "WHALEREIN_HUB_HOST_ID is required for Access pairing".to_string())?;
        let identity = state
            .identity()
            .ok_or_else(|| "the Host identity is unavailable".to_string())?;
        let invitation = whalerein_hub::transport::access::AccessClient::new(access_url)
            .create_pairing_invitation(&host_id, &identity)
            .await
            .map_err(|error| error.to_string())?;
        return Ok(PairingView {
            invitation: invitation.pairing_uri,
            fingerprint: identity.fingerprint(),
            expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
        });
    }
    let hub = state.hub()?;
    let status = hub.service_status();
    if status.mode != Some(whalerein_hub::ServiceMode::Standalone) {
        return Err("Standalone pairing requires Standalone mode".to_string());
    }
    let invitation = hub
        .create_pairing_invitation(Rights::FULL, std::time::Duration::from_secs(600))
        .map_err(|error| error.to_string())?;
    let value = format!(
        "whalerein://pair?invitation={}&secret={}",
        invitation.invitation_id,
        invitation.secret()
    );
    let fingerprint = status
        .authority
        .clone()
        .unwrap_or_else(|| "WhaleRein Hub".to_string());
    let view = PairingView {
        invitation: value,
        fingerprint,
        expires_at_unix_ms: Some(invitation.expires_at_unix_ms),
    };
    {
        let mut pending = state
            .pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some(crate::state::PendingPairing { invitation });
    }
    Ok(view)
}

#[tauri::command]
pub fn cancel_standalone_pairing(state: State<'_, AppState>) -> Result<(), String> {
    let mut pending = state
        .pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *pending = None;
    Ok(())
}

#[tauri::command]
pub fn pairing_status(state: State<'_, AppState>) -> PairingStatus {
    let pending = state
        .pairing
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match pending.as_ref() {
        None => PairingStatus {
            state: "idle".to_string(),
            detail: None,
        },
        Some(pending) => {
            if pending.invitation.expires_at_unix_ms <= whalerein_hub::util::now_unix_ms() {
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
pub fn open_settings_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::windows::open(&app, crate::windows::WindowKind::Settings)
}

#[tauri::command]
pub fn open_pairing_window(app: tauri::AppHandle) -> Result<(), String> {
    crate::windows::open(&app, crate::windows::WindowKind::Pairing)
}

#[tauri::command]
pub fn close_window(app: tauri::AppHandle, label: String) -> Result<(), String> {
    crate::windows::close(&app, &label)
}

#[tauri::command]
pub fn quit_hub(app: tauri::AppHandle, state: State<'_, AppState>) {
    state.shutdown();
    app.exit(0);
}

#[tauri::command]
pub fn service_settings(state: State<'_, AppState>) -> service::ServiceSettings {
    state.service_settings()
}

#[tauri::command]
pub fn set_service_mode(
    state: State<'_, AppState>,
    mode: String,
    cloud_environment: String,
) -> Result<service::ServiceSettings, String> {
    state.set_service_mode(&mode, &cloud_environment)
}

#[tauri::command]
pub async fn begin_cloud_enrollment(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    cloud_environment: String,
) -> Result<service::EnrollmentView, String> {
    let environment = service::CloudEnvironment::parse(&cloud_environment)?;
    let identity = state
        .identity()
        .ok_or_else(|| "the Host identity is unavailable".to_string())?;
    let (data_dir, installation_id) = state.service_location()?;
    let client = service::enrollment_client(environment, &installation_id, (*identity).clone())?;
    let intent = match client.create_intent().await {
        Ok(intent) => intent,
        Err(error) => {
            let message = error.to_string();
            state.fail_enrollment(message.clone());
            return Err(message);
        }
    };
    let generation = state.begin_enrollment(intent.clone());
    let view = state.enrollment_status();
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = async {
            let credential = service::poll_and_enroll(&client, &intent).await?;
            if handle.state::<AppState>().enrollment_generation() != generation {
                return Err("enrollment was superseded by a newer selection".to_string());
            }
            service::persist_enrollment(&data_dir, environment, &credential)
        }
        .await;
        handle
            .state::<AppState>()
            .finish_enrollment(generation, environment, outcome);
    });
    Ok(view)
}

#[tauri::command]
pub fn cloud_enrollment_status(state: State<'_, AppState>) -> service::EnrollmentView {
    state.enrollment_status()
}

#[tauri::command]
pub fn restart_hub_app(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.shutdown();
    let executable = std::env::current_exe()
        .map_err(|error| format!("the Hub executable could not be located: {error}"))?;
    std::process::Command::new(executable)
        .env("WHALEREIN_HUB_OPEN_SETTINGS", "1")
        .spawn()
        .map_err(|error| format!("the Hub could not be restarted: {error}"))?;
    app.exit(0);
    Ok(())
}

#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    let url = service::validate_external_url(&url)?;
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(&url)
        .spawn()
        .map_err(|error| format!("the URL could not be opened: {error}"))?;
    Ok(())
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryView {
    pub approval_url: String,
    pub status: String,
    pub error: Option<String>,
}

static RECOVERY: std::sync::OnceLock<std::sync::Mutex<RecoveryView>> = std::sync::OnceLock::new();

fn recovery_slot() -> &'static std::sync::Mutex<RecoveryView> {
    RECOVERY.get_or_init(|| {
        std::sync::Mutex::new(RecoveryView {
            approval_url: String::new(),
            status: "idle".to_string(),
            error: None,
        })
    })
}

#[tauri::command]
pub fn cloud_recovery_status() -> RecoveryView {
    recovery_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[tauri::command]
pub async fn begin_cloud_recovery(state: State<'_, AppState>) -> Result<RecoveryView, String> {
    let identity = state
        .identity()
        .ok_or_else(|| "the Host identity is unavailable".to_string())?;
    let api = std::env::var("WHALEREIN_CLOUD_API")
        .map_err(|_| "WHALEREIN_CLOUD_API is required for recovery".to_string())?;
    let host_id = std::env::var("WHALEREIN_HUB_HOST_ID")
        .map_err(|_| "WHALEREIN_HUB_HOST_ID is required for recovery".to_string())?;
    let credential_path = std::env::var("WHALEREIN_CLOUD_CREDENTIAL")
        .map_err(|_| "WHALEREIN_CLOUD_CREDENTIAL is required for recovery".to_string())?;
    let client = whalerein_hub::cloud::CloudEnrollment::new(
        whalerein_hub::cloud::CloudEnrollmentConfig {
            api_origin: api,
            host_id,
            display_name: "WhaleRein Hub".to_string(),
            locale: "en".to_string(),
            service: std::env::var("WHALEREIN_CLOUD_SERVICE")
                .unwrap_or_else(|_| "official-local".to_string()),
            environment: std::env::var("WHALEREIN_CLOUD_ENVIRONMENT")
                .unwrap_or_else(|_| "local".to_string()),
            allow_loopback: true,
            ca_pem: std::env::var_os("WHALEREIN_CLOUD_CA")
                .and_then(|path| std::fs::read(path).ok()),
        },
        (*identity).clone(),
    )
    .map_err(|error| error.to_string())?;
    let intent = client
        .create_recovery_intent()
        .await
        .map_err(|error| error.to_string())?;
    let view = RecoveryView {
        approval_url: intent.approval_url.clone(),
        status: "waiting".to_string(),
        error: None,
    };
    *recovery_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = view.clone();
    tauri::async_runtime::spawn(async move {
        let outcome = async {
            let recovered = client.poll_recovery(&intent).await?;
            let credential = client.replace_credential(&recovered).await?;
            let bytes = serde_json::to_vec_pretty(&credential)
                .map_err(|error| whalerein_hub::cloud::CloudError::Invalid(error.to_string()))?;
            std::fs::write(&credential_path, bytes)
                .map_err(|error| whalerein_hub::cloud::CloudError::Invalid(error.to_string()))?;
            Ok::<(), whalerein_hub::cloud::CloudError>(())
        }
        .await;
        let mut slot = recovery_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match outcome {
            Ok(()) => slot.status = "recovered".to_string(),
            Err(error) => {
                slot.status = "failed".to_string();
                slot.error = Some(error.to_string());
            }
        }
    });
    Ok(view)
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn recovery_status_is_idle_and_shared() {
        let initial = cloud_recovery_status();
        assert!(initial.approval_url.is_empty());
        assert_eq!(initial.status, "idle");
        {
            let mut slot = recovery_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.approval_url = "https://console.test/recover".into();
            slot.status = "waiting".into();
        }
        let current = cloud_recovery_status();
        assert_eq!(current.approval_url, "https://console.test/recover");
        assert_eq!(current.status, "waiting");
    }
}

#[cfg(test)]
mod source_profile_tests {
    use super::dsh_profile;

    #[test]
    fn dsh_labels_expose_the_profile_without_paths() {
        assert_eq!(dsh_profile("DSH · web · :3080").as_deref(), Some("web"));
        assert_eq!(
            dsh_profile("DSH · whalerein-debug · 1a2b3c4d").as_deref(),
            Some("whalerein-debug")
        );
        assert_eq!(dsh_profile("Codex"), None);
        assert_eq!(dsh_profile("DSH · "), None);
    }
}
