//! Native macOS menu-bar and Windows notification-area entry point.

use std::{collections::BTreeMap, time::Duration};

use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Listener, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

use crate::auth::SignInState;
use crate::commands::{self, SourceView};
use crate::state::AppState;
use crate::windows::{self, WindowKind};

const TRAY_ID: &str = "whalerein-hub";
#[cfg(target_os = "macos")]
const MARK: &[u8] = include_bytes!("../../../assets/brand/png/whalerein-mark-light-512.png");
#[cfg(not(target_os = "macos"))]
const MARK: &[u8] = include_bytes!("../../../assets/brand/png/whalerein-icon-192.png");

#[derive(Clone, Debug, PartialEq, Eq)]
struct Device {
    id: String,
    name: String,
    connected: bool,
    paired: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrayState {
    standalone: bool,
    signed_in: bool,
    waiting: bool,
    can_reopen_browser: bool,
    email: Option<String>,
    cloud_status: String,
    debug_environment: Option<String>,
    launch_at_login: bool,
    sources: Vec<SourceView>,
    devices: Vec<Device>,
    requests: Vec<(String, String)>,
}

impl TrayState {
    async fn read<R: tauri::Runtime>(app: &AppHandle<R>) -> Self {
        let state = app.state::<AppState>();
        let settings = state.service_settings();
        let login = state.sign_in_status();
        let owner = state.owner_view().unwrap_or_default();
        let mut devices = BTreeMap::new();
        for device in owner
            .paired_devices
            .into_iter()
            .filter(|device| !device.revoked)
        {
            devices.insert(
                device.device_id.clone(),
                Device {
                    id: device.device_id,
                    name: device.display_name,
                    connected: device.connected,
                    paired: true,
                },
            );
        }
        for client in owner.clients {
            devices
                .entry(client.device_id.clone())
                .and_modify(|device| device.connected = true)
                .or_insert(Device {
                    id: client.device_id,
                    name: client.display_name,
                    connected: true,
                    paired: false,
                });
        }
        Self {
            standalone: settings.mode == "standalone",
            signed_in: settings.account_email.is_some(),
            waiting: login.state == SignInState::Waiting,
            can_reopen_browser: login.url.is_some(),
            email: settings.account_email,
            cloud_status: owner.runtime.cloud.state.to_string(),
            debug_environment: settings
                .allow_environment_selection
                .then_some(settings.cloud_environment),
            launch_at_login: app.autolaunch().is_enabled().unwrap_or(false),
            sources: commands::source_views(state.inner())
                .await
                .unwrap_or_default(),
            devices: devices.into_values().collect(),
            requests: owner
                .pairing_requests
                .into_iter()
                .map(|request| (request.claim_id, request.display_name))
                .collect(),
        }
    }

    fn live_count(&self) -> usize {
        self.devices
            .iter()
            .filter(|device| device.connected)
            .count()
    }

    fn tooltip(&self) -> String {
        let shared = self
            .sources
            .iter()
            .filter(|source| source.remote_enabled)
            .count();
        let status = if self.standalone {
            "Standalone"
        } else if self.waiting {
            "Signing in"
        } else if !self.signed_in {
            "Signed out"
        } else if self.cloud_status == "ready" {
            "Connected"
        } else {
            "Connecting"
        };
        format!(
            "WhaleRein Hub · {status}\n{shared} shared · {} connected",
            self.live_count()
        )
    }
}

fn item(
    app: &AppHandle,
    id: impl Into<tauri::menu::MenuId>,
    label: impl AsRef<str>,
    enabled: bool,
) -> tauri::Result<MenuItem<tauri::Wry>> {
    MenuItem::with_id(
        app,
        id,
        label.as_ref().replace('&', "&&"),
        enabled,
        None::<&str>,
    )
}

fn checked(
    app: &AppHandle,
    id: impl Into<tauri::menu::MenuId>,
    label: impl AsRef<str>,
    enabled: bool,
    selected: bool,
) -> tauri::Result<CheckMenuItem<tauri::Wry>> {
    CheckMenuItem::with_id(
        app,
        id,
        label.as_ref().replace('&', "&&"),
        enabled,
        selected,
        None::<&str>,
    )
}

const INLINE_AGENT_LIMIT: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
enum AgentEntry {
    Item {
        id: String,
        label: String,
        enabled: bool,
    },
    Check {
        id: String,
        label: String,
        enabled: bool,
        checked: bool,
    },
}

fn agent_entries(sources: &[SourceView]) -> Vec<AgentEntry> {
    if sources.is_empty() {
        return vec![
            AgentEntry::Item {
                id: "agents-empty".to_owned(),
                label: "No local agents found".to_owned(),
                enabled: false,
            },
            AgentEntry::Item {
                id: "refresh".to_owned(),
                label: "Refresh agents".to_owned(),
                enabled: true,
            },
        ];
    }
    sources
        .iter()
        .map(|source| {
            let name = source.label.as_str();
            if source.conflict || source.status == "identityUnstable" {
                let detail = if source.conflict {
                    "profile conflict"
                } else {
                    "profile identity unavailable"
                };
                AgentEntry::Item {
                    id: format!("warning:{}", source.id),
                    label: format!("{name} ({detail})"),
                    enabled: false,
                }
            } else if source.status == "needsSetup" {
                let (action, label) = commands::source_setup_menu(&source.product);
                AgentEntry::Item {
                    id: format!("{action}:{}", source.id),
                    label: format!("{name} · {label}"),
                    enabled: source.can_toggle,
                }
            } else {
                let action = if source.remote_enabled {
                    "unshare"
                } else {
                    "share"
                };
                AgentEntry::Check {
                    id: format!("{action}:{}", source.id),
                    label: name.to_owned(),
                    enabled: source.can_toggle,
                    checked: source.remote_enabled,
                }
            }
        })
        .collect()
}

fn should_inline_agents(sources: &[SourceView]) -> bool {
    sources.len() <= INLINE_AGENT_LIMIT
}

fn menu(app: &AppHandle, view: &TrayState) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    menu.append(&item(app, "settings", "Open Hub…", true)?)?;
    menu.append(&item(app, "advanced", "Advanced…", true)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    if view.standalone {
        menu.append(&item(app, "pairing", "Pair a device…", true)?)?;
        for (id, name) in &view.requests {
            let request = Submenu::new(app, format!("Pair {}", name.replace('&', "&&")), true)?;
            request.append(&item(app, format!("approve:{id}"), "Approve…", true)?)?;
            request.append(&item(app, format!("reject:{id}"), "Reject…", true)?)?;
            menu.append(&request)?;
        }
    } else if view.waiting {
        menu.append(&item(app, "waiting", "Waiting for browser…", false)?)?;
        menu.append(&item(
            app,
            "reopen-browser",
            "Reopen browser…",
            view.can_reopen_browser,
        )?)?;
        menu.append(&item(app, "cancel-sign-in", "Cancel sign-in", true)?)?;
    } else if view.signed_in {
        menu.append(&item(
            app,
            "account",
            view.email.as_deref().unwrap_or("Signed in"),
            false,
        )?)?;
        menu.append(&item(app, "sign-out", "Sign out…", true)?)?;
        if matches!(
            view.cloud_status.as_str(),
            "connecting" | "degraded" | "disabled" | "stopped"
        ) {
            menu.append(&item(app, "connection", "Reconnecting…", false)?)?;
            menu.append(&item(app, "retry", "Retry now", true)?)?;
        }
    } else {
        menu.append(&item(app, "sign-in", "Sign in with browser…", true)?)?;
    }

    menu.append(&PredefinedMenuItem::separator(app)?)?;
    let entries = agent_entries(&view.sources);
    if should_inline_agents(&view.sources) {
        menu.append(&item(app, "agents-header", "Agents", false)?)?;
        for entry in entries {
            match entry {
                AgentEntry::Item { id, label, enabled } => {
                    menu.append(&item(app, id, label, enabled)?)?;
                }
                AgentEntry::Check {
                    id,
                    label,
                    enabled,
                    checked: selected,
                } => {
                    menu.append(&checked(app, id, label, enabled, selected)?)?;
                }
            }
        }
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    } else {
        let agents = Submenu::new(app, "Agents", true)?;
        for entry in entries {
            match entry {
                AgentEntry::Item { id, label, enabled } => {
                    agents.append(&item(app, id, label, enabled)?)?;
                }
                AgentEntry::Check {
                    id,
                    label,
                    enabled,
                    checked: selected,
                } => {
                    agents.append(&checked(app, id, label, enabled, selected)?)?;
                }
            }
        }
        menu.append(&agents)?;
    }

    let devices = Submenu::new(
        app,
        format!("Devices ({})", view.live_count()),
        !view.devices.is_empty(),
    )?;
    for device in &view.devices {
        let row = Submenu::new(app, device.name.replace('&', "&&"), true)?;
        row.append(&item(
            app,
            format!("disconnect:{}", device.id),
            "Disconnect",
            device.connected,
        )?)?;
        if view.standalone && device.paired {
            row.append(&item(
                app,
                format!("revoke:{}", device.id),
                "Revoke…",
                true,
            )?)?;
        }
        devices.append(&row)?;
    }
    if view.live_count() > 0 {
        devices.append(&item(app, "disconnect-all", "Disconnect all…", true)?)?;
    }
    menu.append(&devices)?;
    if let Some(current) = &view.debug_environment {
        let environments = Submenu::new(app, "DEBUG · Cloud environment", !view.standalone)?;
        for (id, label) in [
            ("production", "Production"),
            ("staging", "Staging"),
            ("local", "Local"),
        ] {
            environments.append(&checked(
                app,
                format!("environment:{id}"),
                label,
                true,
                current == id,
            )?)?;
        }
        menu.append(&environments)?;
    }
    menu.append(&checked(
        app,
        "autostart",
        "Launch at login",
        true,
        view.launch_at_login,
    )?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&item(app, "quit", "Quit WhaleRein Hub", true)?)?;
    Ok(menu)
}

async fn confirm_impact<R: tauri::Runtime>(
    app: &AppHandle<R>,
    title: &str,
    message: &str,
    count: usize,
) -> Result<bool, String> {
    commands::confirm(app, title.into(), commands::device_impact(message, count)).await
}

async fn act<R: tauri::Runtime>(
    app: &AppHandle<R>,
    state: State<'_, AppState>,
    id: &str,
) -> Result<(), String> {
    let live_count = || {
        state
            .owner_view()
            .map(|owner| owner.clients.len())
            .unwrap_or_default()
    };
    match id {
        "sign-in" => {
            state.begin_cloud_sign_in(app.clone(), false).await?;
        }
        "reopen-browser" => {
            if let Some(url) = state.sign_in_status().url {
                commands::open_external_url(url)?;
            }
        }
        "cancel-sign-in" => {
            if commands::confirm(
                app,
                "Cancel sign-in?".into(),
                "You can sign in again at any time.".into(),
            )
            .await?
            {
                state.cancel_cloud_sign_in();
            }
        }
        "sign-out" => {
            if confirm_impact(
                app,
                "Sign out of WhaleRein Cloud?",
                "This removes the Cloud account from this Hub.",
                live_count(),
            )
            .await?
            {
                commands::sign_out_cloud(app.clone(), state).await?;
            }
        }
        "retry" => state.retry_cloud(app.clone()).await?,
        "quit" => commands::quit_hub(app.clone(), state).await?,
        "refresh" => {
            commands::source_views(state.inner()).await?;
        }
        "autostart" => {
            let manager = app.autolaunch();
            if manager.is_enabled().map_err(|error| error.to_string())? {
                manager.disable()
            } else {
                manager.enable()
            }
            .map_err(|error| error.to_string())?;
        }
        "disconnect-all" => {
            if confirm_impact(
                app,
                "Disconnect all devices?",
                "These devices can reconnect while they have access.",
                live_count(),
            )
            .await?
            {
                for client in state.owner_view()?.clients {
                    state.disconnect_owner_device(&client.device_id)?;
                }
            }
        }
        _ => {
            let Some((action, target)) = id.split_once(':') else {
                return Ok(());
            };
            match action {
                "share" | "unshare" => {
                    state.toggle_owner_agent(target, action == "share").await?;
                }
                "connect" => windows::open_codex_setup(app, target)?,
                "disconnect" => state.disconnect_owner_device(target)?,
                "revoke" => {
                    let active = state
                        .owner_view()?
                        .clients
                        .iter()
                        .any(|client| client.device_id == target);
                    if confirm_impact(
                        app,
                        "Revoke device access?",
                        "The device must pair again to reconnect.",
                        usize::from(active),
                    )
                    .await?
                    {
                        state.revoke_owner_device(target)?;
                    }
                }
                "approve" | "reject" => {
                    let (title, message) = if action == "approve" {
                        (
                            "Approve pairing?",
                            "Allow this device to use shared agents?",
                        )
                    } else {
                        ("Reject pairing?", "Deny this device's pairing request?")
                    };
                    if commands::confirm(app, title.into(), message.into()).await? {
                        state.decide_owner_pairing(target, action == "approve")?;
                    }
                }
                "environment"
                    if confirm_impact(
                        app,
                        "Switch Cloud environment?",
                        "This changes the Cloud service used by Hub.",
                        live_count(),
                    )
                    .await? =>
                {
                    state
                        .switch_service_mode(app.clone(), "cloud", target)
                        .await?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

pub fn install(app: &AppHandle) -> tauri::Result<()> {
    let initial = Menu::with_items(
        app,
        &[
            &item(app, "settings", "Open Hub…", true)?,
            &item(app, "quit", "Quit WhaleRein Hub", true)?,
        ],
    )?;
    let builder = TrayIconBuilder::with_id(TRAY_ID);
    let icon = Image::from_bytes(MARK)?;
    #[cfg(target_os = "macos")]
    let builder = builder.icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.icon(icon);
    builder
        .tooltip("WhaleRein Hub")
        .menu(&initial)
        .show_menu_on_left_click(!cfg!(target_os = "windows"))
        .show_menu_on_right_click(true)
        .on_tray_icon_event(|tray, event| {
            if cfg!(target_os = "windows")
                && matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                )
            {
                let _ = windows::open(tray.app_handle(), WindowKind::Settings);
            }
        })
        .on_menu_event(|app, event| {
            let id = event.id().as_ref().to_owned();
            let window = match id.as_str() {
                "settings" => Some(WindowKind::Settings),
                "advanced" => Some(WindowKind::Advanced),
                "pairing" => Some(WindowKind::Pairing),
                _ => None,
            };
            if let Some(window) = window {
                let _ = windows::open(app, window);
            } else {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = act(&app, app.state::<AppState>(), &id).await {
                        app.dialog()
                            .message(error)
                            .title("WhaleRein Hub")
                            .kind(MessageDialogKind::Error)
                            .show(|_| {});
                    }
                    commands::notify_changed(&app);
                });
            }
        })
        .build(app)?;
    let wake = std::sync::Arc::new(tokio::sync::Notify::new());
    let listener = wake.clone();
    app.listen("hub-state-changed", move |_| listener.notify_one());
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut previous = None;
        loop {
            let next = TrayState::read(&app).await;
            if previous.as_ref() != Some(&next) {
                previous = Some(next.clone());
                let main = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if let Some(tray) = main.tray_by_id(TRAY_ID) {
                        if let Ok(menu) = menu(&main, &next) {
                            let _ = tray.set_menu(Some(menu));
                            let _ = tray.set_tooltip(Some(next.tooltip()));
                        }
                    }
                    commands::notify_changed(&main);
                });
            }
            tokio::select! {
                _ = wake.notified() => tokio::time::sleep(Duration::from_millis(150)).await,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_tray_mark_is_a_decodable_image() {
        let mark = Image::from_bytes(MARK).unwrap();
        assert!(mark.width() > 0);
        assert_eq!(mark.width(), mark.height());
    }

    #[test]
    fn confirmation_counts_only_live_devices() {
        assert_eq!(commands::device_impact("Sign out?", 0), "Sign out?");
        assert!(commands::device_impact("Sign out?", 1)
            .ends_with("1 connected device will be disconnected."));
        assert!(commands::device_impact("Sign out?", 2)
            .ends_with("2 connected devices will be disconnected."));
    }

    fn sample_source(id: &str, product: &str, status: &str, remote_enabled: bool) -> SourceView {
        SourceView {
            id: id.to_owned(),
            product: product.to_owned(),
            label: format!("{product} · {id}"),
            agent_id: None,
            profile: Some(id.to_owned()),
            clients: 0,
            conflict: false,
            status: status.to_owned(),
            remote_enabled,
            can_toggle: true,
            read_only: false,
            detail: None,
            capabilities: Vec::new(),
            app_server: None,
        }
    }

    #[test]
    fn empty_agents_show_disabled_placeholder_and_refresh() {
        let entries = agent_entries(&[]);
        assert_eq!(
            entries,
            vec![
                AgentEntry::Item {
                    id: "agents-empty".to_owned(),
                    label: "No local agents found".to_owned(),
                    enabled: false,
                },
                AgentEntry::Item {
                    id: "refresh".to_owned(),
                    label: "Refresh agents".to_owned(),
                    enabled: true,
                },
            ]
        );
        assert!(should_inline_agents(&[]));
    }

    #[test]
    fn agents_inline_up_to_four_and_collapse_above_four() {
        let four: Vec<_> = (0..4)
            .map(|i| sample_source(&format!("p{i}"), "dsh", "ready", true))
            .collect();
        assert!(should_inline_agents(&four));
        let mut five = four;
        five.push(sample_source("p4", "codex", "needsSetup", false));
        assert!(!should_inline_agents(&five));

        let entries = agent_entries(&five);
        assert!(matches!(
            entries[0],
            AgentEntry::Check {
                checked: true,
                enabled: true,
                ..
            }
        ));
        assert!(matches!(
            &entries[4],
            AgentEntry::Item { id, label, enabled: true }
            if id == "connect:p4" && label.ends_with("Connect…")
        ));
    }
}

#[cfg(test)]
mod harness_tests {
    use std::sync::Arc;

    use super::*;
    use crate::test_support::standalone_app;

    fn sample_source(id: &str, product: &str, status: &str, remote_enabled: bool) -> SourceView {
        SourceView {
            id: id.to_owned(),
            product: product.to_owned(),
            label: format!("{product} · {id}"),
            agent_id: None,
            profile: Some(id.to_owned()),
            clients: 0,
            conflict: false,
            status: status.to_owned(),
            remote_enabled,
            can_toggle: true,
            read_only: false,
            detail: None,
            capabilities: Vec::new(),
            app_server: None,
        }
    }

    fn view() -> TrayState {
        TrayState {
            standalone: false,
            signed_in: false,
            waiting: false,
            can_reopen_browser: false,
            email: None,
            cloud_status: "disabled".to_string(),
            debug_environment: None,
            launch_at_login: false,
            sources: Vec::new(),
            devices: Vec::new(),
            requests: Vec::new(),
        }
    }

    fn device(id: &str, connected: bool) -> Device {
        Device {
            id: id.to_string(),
            name: format!("Device {id}"),
            connected,
            paired: true,
        }
    }

    #[test]
    fn live_count_counts_only_connected_devices() {
        let mut state = view();
        assert_eq!(state.live_count(), 0);
        state.devices = vec![device("a", true), device("b", false), device("c", true)];
        assert_eq!(state.live_count(), 2);
    }

    #[test]
    fn tooltip_reports_mode_sign_in_and_sharing_status() {
        let mut state = view();
        state.standalone = true;
        assert!(state.tooltip().starts_with("WhaleRein Hub · Standalone"));
        assert!(state.tooltip().ends_with("0 shared · 0 connected"));

        let mut state = view();
        state.waiting = true;
        assert!(state.tooltip().contains("Signing in"));
        state.waiting = false;
        state.signed_in = false;
        assert!(state.tooltip().contains("Signed out"));

        state.signed_in = true;
        state.cloud_status = "ready".to_string();
        assert!(state.tooltip().contains("Connected"));
        state.cloud_status = "connecting".to_string();
        assert!(state.tooltip().contains("Connecting"));
    }

    #[test]
    fn tooltip_counts_shared_sources() {
        let mut state = view();
        state.sources = vec![
            sample_source("a", "dsh", "ready", true),
            sample_source("b", "codex", "off", false),
            sample_source("c", "dsh", "ready", true),
        ];
        state.devices = vec![device("one", true), device("two", false)];
        assert!(state.tooltip().ends_with("2 shared · 1 connected"));
    }

    #[test]
    fn agent_entries_warn_conflicts_and_route_setup_menus() {
        let conflict = sample_source("conflict", "dsh", "ready", false);
        let mut conflict = conflict;
        conflict.conflict = true;
        let unstable = sample_source("unstable", "dsh", "identityUnstable", false);
        let setup = sample_source("setup", "codex", "needsSetup", false);
        let mut setup = setup;
        setup.can_toggle = true;
        let enabled = sample_source("enabled", "dsh", "ready", true);
        let disabled = sample_source("disabled", "dsh", "off", false);
        let entries = agent_entries(&[conflict, unstable, setup, enabled, disabled]);
        assert_eq!(
            entries[0],
            AgentEntry::Item {
                id: "warning:conflict".to_string(),
                label: "dsh · conflict (profile conflict)".to_string(),
                enabled: false,
            }
        );
        assert_eq!(
            entries[1],
            AgentEntry::Item {
                id: "warning:unstable".to_string(),
                label: "dsh · unstable (profile identity unavailable)".to_string(),
                enabled: false,
            }
        );
        assert_eq!(
            entries[2],
            AgentEntry::Item {
                id: "connect:setup".to_string(),
                label: "codex · setup · Connect…".to_string(),
                enabled: true,
            }
        );
        assert_eq!(
            entries[3],
            AgentEntry::Check {
                id: "unshare:enabled".to_string(),
                label: "dsh · enabled".to_string(),
                enabled: true,
                checked: true,
            }
        );
        assert_eq!(
            entries[4],
            AgentEntry::Check {
                id: "share:disabled".to_string(),
                label: "dsh · disabled".to_string(),
                enabled: true,
                checked: false,
            }
        );
    }

    #[tokio::test]
    async fn tray_read_projects_settings_sign_in_and_sources() {
        let (app, _runtime) = standalone_app().await;
        let read = TrayState::read(&app.handle()).await;
        assert!(read.standalone);
        assert!(!read.signed_in);
        assert!(!read.waiting);
        assert!(read.sources.is_empty());
        assert!(read.requests.is_empty());
        assert!(read.devices.is_empty());
        assert_eq!(read.debug_environment.is_some(), cfg!(debug_assertions));
        assert!(read.tooltip().starts_with("WhaleRein Hub · Standalone"));

        let cloud = crate::test_support::MockApp::new();
        cloud.configure(crate::service::Mode::Cloud, None);
        let _cloud_runtime = crate::test_support::start_runtime(&cloud).await;
        cloud.state().set_sign_in_view(
            crate::auth::SignInView {
                state: SignInState::Waiting,
                url: Some("https://login.whalerein.com/oidc".to_string()),
                error: None,
            },
            3,
        );
        assert_eq!(
            cloud.state().sign_in_status().state,
            SignInState::Waiting,
            "sign-in view was not stored"
        );
        let waiting = TrayState::read(&cloud.handle()).await;
        assert!(!waiting.standalone);
        assert!(waiting.waiting);
        assert!(waiting.can_reopen_browser);
        assert!(waiting.tooltip().contains("Signing in"));
    }

    #[tokio::test]
    async fn tray_actions_refresh_ignore_unknown_ids_and_open_codex_setup() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        act(&app.handle(), state.clone(), "refresh").await.unwrap();
        act(&app.handle(), state.clone(), "not-an-action")
            .await
            .unwrap();
        act(&app.handle(), state.clone(), "unknown:target")
            .await
            .unwrap();
        act(&app.handle(), state.clone(), "connect:public-codex")
            .await
            .unwrap();
        assert!(app.handle().get_webview_window("settings").is_some());
        // Without a relay the owner view is unavailable, and the action says so.
        let error = act(&app.handle(), state.clone(), "disconnect:missing")
            .await
            .unwrap_err();
        assert_eq!(error, "The Host relay is unavailable.");
    }

    #[tokio::test]
    async fn tray_share_and_unshare_toggle_the_discovered_source() {
        use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        state
            .hub()
            .unwrap()
            .register_adapter(Arc::new(SyntheticAdapter::new(vec![
                SyntheticInstanceSpec::new(
                    "synthetic-registration",
                    "Synthetic · web",
                    "synthetic-fingerprint",
                    whalerein_hub::StoreKind::Isolated,
                ),
            ])))
            .unwrap();
        commands::source_views(state.inner()).await.unwrap();
        act(&app.handle(), state.clone(), "share:synthetic-registration")
            .await
            .unwrap();
        assert!(state
            .hub()
            .unwrap()
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));
        act(
            &app.handle(),
            state.clone(),
            "unshare:synthetic-registration",
        )
        .await
        .unwrap();
        assert!(!state
            .hub()
            .unwrap()
            .owner_catalog()
            .unwrap()
            .iter()
            .any(|instance| instance.checked));
    }

    #[tokio::test]
    async fn tray_reopen_browser_without_a_url_is_a_no_op() {
        let (app, _runtime) = standalone_app().await;
        act(&app.handle(), app.state(), "reopen-browser")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn tray_read_reports_a_signed_in_account() {
        let app = crate::test_support::MockApp::new();
        app.configure(
            crate::service::Mode::Cloud,
            Some(crate::auth::test_account("owner@example.test")),
        );
        let _runtime = crate::test_support::start_runtime(&app).await;
        let read = TrayState::read(&app.handle()).await;
        assert!(read.signed_in);
        assert_eq!(read.email.as_deref(), Some("owner@example.test"));
        assert_eq!(read.cloud_status, "disabled");
        assert!(!read.standalone);
        assert!(read.tooltip().contains("Connecting"));
    }

    #[test]
    fn agent_entries_show_disabled_setup_rows() {
        let mut setup = sample_source("setup", "dsh", "needsSetup", false);
        setup.can_toggle = false;
        assert_eq!(
            agent_entries(&[setup]),
            vec![AgentEntry::Item {
                id: "share:setup".to_string(),
                label: "dsh · setup · Install plugin…".to_string(),
                enabled: false,
            }]
        );
    }

    #[tokio::test]
    async fn tray_retry_without_an_account_is_a_no_op() {
        let app = crate::test_support::MockApp::new();
        app.configure(crate::service::Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        act(&app.handle(), app.state(), "retry").await.unwrap();
    }
}
