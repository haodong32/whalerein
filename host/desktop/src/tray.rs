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
#[cfg(all(not(target_os = "macos"), feature = "preview"))]
const MARK: &[u8] = include_bytes!("../icons/preview/128x128@2x.png");
#[cfg(all(not(target_os = "macos"), not(feature = "preview")))]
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
    /// A self-hosted server profile is bound for the selected Standalone mode.
    /// An un-enrolled Standalone Hub only has the installation-id placeholder
    /// authority, which cannot store sharing state durably (DESKTOP-4).
    standalone_bound: bool,
    signed_in: bool,
    waiting: bool,
    can_reopen_browser: bool,
    email: Option<String>,
    cloud_status: String,
    debug_environment: Option<String>,
    launch_at_login: bool,
    prevent_sleep: bool,
    sleep_guard_active: bool,
    sources: Vec<SourceView>,
    devices: Vec<Device>,
}

impl TrayState {
    async fn read<R: tauri::Runtime>(app: &AppHandle<R>) -> Self {
        let state = app.state::<AppState>();
        // One owner catalog projection feeds this whole tick: the keep-awake
        // contract, the runtime/owner snapshot and the source/control rows.
        let catalog = state.hub().ok().and_then(|hub| hub.owner_catalog().ok());
        let catalog = catalog.as_deref();
        state.sync_sleep_guard_with_catalog(catalog.unwrap_or(&[]));
        let settings = state.service_settings();
        let login = state.sign_in_status();
        let owner = state.owner_view_with_catalog(catalog).ok();
        // On a catalog failure fall back to the regular command so its error
        // handling stays identical to a direct `list_sources` read.
        let sources = match catalog {
            Some(catalog) => commands::source_views_with_catalog(state.inner(), catalog)
                .await
                .ok(),
            None => commands::source_views(state.inner()).await.ok(),
        };
        if let Some(sources) = sources.as_ref() {
            // Reuse this discovery pass for OS notifications instead of running
            // a duplicate `source_views` query on every `hub-state-changed`.
            crate::notifications::publish(
                app,
                crate::notifications::NotificationInput::collect(sources),
            );
        }
        let owner = owner.unwrap_or_default();
        let sources = sources.unwrap_or_default();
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
            standalone_bound: settings.standalone.is_some(),
            signed_in: settings.account_email.is_some(),
            waiting: login.state == SignInState::Waiting,
            can_reopen_browser: login.url.is_some(),
            email: settings.account_email,
            cloud_status: owner.runtime.cloud.state.to_string(),
            debug_environment: settings
                .allow_environment_selection
                .then_some(settings.cloud_environment),
            launch_at_login: crate::build_info::autostart_app_name().is_some()
                && app.autolaunch().is_enabled().unwrap_or(false),
            prevent_sleep: settings.prevent_sleep,
            sleep_guard_active: state.sleep_guard_active(),
            sources,
            devices: devices.into_values().collect(),
        }
    }

    fn live_count(&self) -> usize {
        self.devices
            .iter()
            .filter(|device| device.connected)
            .count()
    }

    /// Whether the selected service authority accepts sharing toggles: a bound
    /// self-hosted server in Standalone mode, or an active account session in
    /// Cloud mode.
    fn allow_sharing(&self) -> bool {
        if self.standalone {
            self.standalone_bound
        } else {
            self.signed_in
        }
    }

    /// Short status indicator shown beside the macOS menu-bar icon only when
    /// owner attention is needed. Normal healthy or unconfigured states stay
    /// quiet (`None`).
    #[cfg(any(target_os = "macos", test))]
    fn status_title(&self) -> Option<String> {
        if !self.allow_sharing() {
            return None;
        }
        let shared_agent_fault = self.sources.iter().any(|source| {
            source.remote_enabled && (source.conflict || source.status == "identityUnstable")
        });
        let cloud_relay_fault = !self.standalone
            && matches!(
                self.cloud_status.as_str(),
                "degraded" | "disabled" | "stopped"
            );
        (shared_agent_fault || cloud_relay_fault).then(|| " !".to_owned())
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
        } else {
            match self.cloud_status.as_str() {
                "ready" => "Connected",
                "connecting" => "Connecting",
                "degraded" => "Reconnecting",
                // A stopped relay (transport failure) or a disabled Cloud
                // selection (no relay composed yet) is not a connection in
                // progress; report it the same way the Hub windows do.
                _ => "Relay offline",
            }
        };
        // Only claim "awake" while the OS assertion is actually held.
        let awake = if self.sleep_guard_active {
            " · awake"
        } else {
            ""
        };
        format!(
            "{} · {status}{awake}\n{shared} shared · {} connected",
            crate::build_info::display_name(),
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

fn agent_entries(sources: &[SourceView], allow_sharing: bool) -> Vec<AgentEntry> {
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
    let mut entries: Vec<AgentEntry> = sources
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
                    enabled: source.can_toggle && (action != "share" || allow_sharing),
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
                    enabled: source.can_toggle && allow_sharing,
                    checked: source.remote_enabled,
                }
            }
        })
        .collect();
    // Refresh must stay reachable in both inline and submenu layouts; without
    // this row it disappeared from the tray as soon as one agent was found.
    entries.push(AgentEntry::Item {
        id: "refresh".to_owned(),
        label: "Refresh agents".to_owned(),
        enabled: true,
    });
    entries
}

fn should_inline_agents(sources: &[SourceView]) -> bool {
    sources.len() <= INLINE_AGENT_LIMIT
}

/// One renderable tray menu row, independent of native menu handles.
///
/// The plan is pure data: it carries the same ids, labels, enabled state and
/// check state the native menu renders. Tests assert it directly on every
/// platform, while [`menu`] remains a thin Wry renderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuNode {
    Item {
        id: String,
        label: String,
        enabled: bool,
    },
    Check {
        id: String,
        label: String,
        enabled: bool,
        selected: bool,
    },
    Separator,
    Submenu {
        label: String,
        enabled: bool,
        children: Vec<MenuNode>,
    },
}

fn item_node(id: impl Into<String>, label: impl Into<String>, enabled: bool) -> MenuNode {
    MenuNode::Item {
        id: id.into(),
        label: label.into(),
        enabled,
    }
}

fn check_node(
    id: impl Into<String>,
    label: impl Into<String>,
    enabled: bool,
    selected: bool,
) -> MenuNode {
    MenuNode::Check {
        id: id.into(),
        label: label.into(),
        enabled,
        selected,
    }
}

fn agent_node(entry: AgentEntry) -> MenuNode {
    match entry {
        AgentEntry::Item { id, label, enabled } => item_node(id, label, enabled),
        AgentEntry::Check {
            id,
            label,
            enabled,
            checked,
        } => check_node(id, label, enabled, checked),
    }
}

/// Build the complete tray menu as pure data in render order.
fn menu_plan(view: &TrayState) -> Vec<MenuNode> {
    menu_plan_for(view, crate::build_info::channel())
}

fn menu_plan_for(view: &TrayState, channel: crate::build_info::BuildChannel) -> Vec<MenuNode> {
    let mut rows = vec![
        item_node("settings", "Open Hub…", true),
        item_node("advanced", "Advanced…", true),
        item_node("open-logs", "Open Logs Folder", true),
        MenuNode::Separator,
    ];
    if view.standalone {
        rows.push(item_node(
            "pairing",
            "Pair a device…",
            view.standalone_bound,
        ));
    } else if view.waiting {
        rows.push(item_node("waiting", "Waiting for browser…", false));
        rows.push(item_node(
            "reopen-browser",
            "Reopen browser…",
            view.can_reopen_browser,
        ));
        rows.push(item_node("cancel-sign-in", "Cancel sign-in", true));
    } else if view.signed_in {
        rows.push(item_node(
            "account",
            view.email.as_deref().unwrap_or("Signed in"),
            false,
        ));
        rows.push(item_node("sign-out", "Sign out…", true));
        let connection_label = match view.cloud_status.as_str() {
            "connecting" => Some("Connecting…"),
            "degraded" => Some("Reconnecting…"),
            "disabled" | "stopped" => Some("Relay offline"),
            _ => None,
        };
        if let Some(label) = connection_label {
            rows.push(item_node("connection", label, false));
            rows.push(item_node("retry", "Retry now", true));
        }
    } else {
        rows.push(item_node("sign-in", "Sign in with browser…", true));
    }

    rows.push(MenuNode::Separator);
    let entries: Vec<MenuNode> = agent_entries(&view.sources, view.allow_sharing())
        .into_iter()
        .map(agent_node)
        .collect();
    if should_inline_agents(&view.sources) {
        rows.push(item_node("agents-header", "Agents", false));
        rows.extend(entries);
        rows.push(MenuNode::Separator);
    } else {
        rows.push(MenuNode::Submenu {
            label: "Agents".to_string(),
            enabled: true,
            children: entries,
        });
    }

    let mut devices = Vec::new();
    for device in &view.devices {
        let mut row = vec![item_node(
            format!("disconnect:{}", device.id),
            "Disconnect",
            device.connected,
        )];
        if view.standalone && device.paired {
            row.push(item_node(format!("revoke:{}", device.id), "Revoke…", true));
        }
        devices.push(MenuNode::Submenu {
            label: device.name.clone(),
            enabled: true,
            children: row,
        });
    }
    if view.live_count() > 0 {
        devices.push(item_node("disconnect-all", "Disconnect all…", true));
    }
    rows.push(MenuNode::Submenu {
        label: format!("Devices ({})", view.live_count()),
        enabled: !view.devices.is_empty(),
        children: devices,
    });

    if let Some(current) = &view.debug_environment {
        let environments = ["production", "staging", "local"]
            .into_iter()
            .map(|id| {
                let label = match id {
                    "production" => "Production",
                    "staging" => "Staging",
                    _ => "Local",
                };
                check_node(format!("environment:{id}"), label, true, current == id)
            })
            .collect();
        rows.push(MenuNode::Submenu {
            label: crate::build_info::environment_menu_label().to_string(),
            enabled: !view.standalone,
            children: environments,
        });
    }
    if channel.autostart_app_name().is_some() {
        rows.push(check_node(
            "autostart",
            "Launch at login",
            true,
            view.launch_at_login,
        ));
    }
    rows.push(check_node(
        "prevent-sleep",
        "Keep awake while sharing",
        true,
        view.prevent_sleep,
    ));
    rows.push(MenuNode::Separator);
    rows.push(item_node(
        "quit",
        crate::build_info::quit_menu_label(),
        true,
    ));
    rows
}

/// Initial native menu shown before the first state projection arrives.
fn initial_menu_plan() -> Vec<MenuNode> {
    vec![
        item_node("settings", "Open Hub…", true),
        item_node("quit", crate::build_info::quit_menu_label(), true),
    ]
}

/// The tray tooltip before state is known.
fn tray_tooltip() -> &'static str {
    crate::build_info::display_name()
}

/// The bundled tray mark for this platform.
fn tray_mark() -> &'static [u8] {
    MARK
}

/// Map a menu event id onto the window it opens, if any.
fn menu_window(id: &str) -> Option<WindowKind> {
    match id {
        "settings" => Some(WindowKind::Settings),
        "advanced" => Some(WindowKind::Advanced),
        "pairing" => Some(WindowKind::Pairing),
        _ => None,
    }
}

fn escape_label(label: &str) -> String {
    label.replace('&', "&&")
}

fn menu(app: &AppHandle, view: &TrayState) -> tauri::Result<Menu<tauri::Wry>> {
    render_menu(app, &menu_plan(view))
}

fn render_menu(app: &AppHandle, nodes: &[MenuNode]) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    for node in render_nodes(app, nodes)? {
        menu.append(node.as_ref())?;
    }
    Ok(menu)
}

fn render_nodes(
    app: &AppHandle,
    nodes: &[MenuNode],
) -> tauri::Result<Vec<Box<dyn tauri::menu::IsMenuItem<tauri::Wry>>>> {
    let mut rendered: Vec<Box<dyn tauri::menu::IsMenuItem<tauri::Wry>>> =
        Vec::with_capacity(nodes.len());
    for node in nodes {
        rendered.push(match node {
            MenuNode::Item { id, label, enabled } => {
                Box::new(item(app, id.as_str(), label, *enabled)?)
            }
            MenuNode::Check {
                id,
                label,
                enabled,
                selected,
            } => Box::new(checked(app, id.as_str(), label, *enabled, *selected)?),
            MenuNode::Separator => Box::new(PredefinedMenuItem::separator(app)?),
            MenuNode::Submenu {
                label,
                enabled,
                children,
            } => {
                let submenu = Submenu::new(app, escape_label(label), *enabled)?;
                for child in render_nodes(app, children)? {
                    submenu.append(child.as_ref())?;
                }
                Box::new(submenu)
            }
        });
    }
    Ok(rendered)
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
        "open-logs" => commands::open_logs_folder(state)?,
        "quit" => commands::quit_hub(app.clone(), state).await?,
        "refresh" => {
            commands::source_views(state.inner()).await?;
        }
        "autostart" => {
            if crate::build_info::autostart_app_name().is_none() {
                return Ok(());
            }
            let manager = app.autolaunch();
            if manager.is_enabled().map_err(|error| error.to_string())? {
                manager.disable()
            } else {
                manager.enable()
            }
            .map_err(|error| error.to_string())?;
        }
        "prevent-sleep" => {
            let enabled = state.service_settings().prevent_sleep;
            state.set_prevent_sleep(!enabled).await?;
            commands::notify_changed(app);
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
    // Apply the persisted keep-awake contract once before the first projection.
    app.state::<AppState>().sync_sleep_guard();
    let initial = render_menu(app, &initial_menu_plan())?;
    let builder = TrayIconBuilder::with_id(TRAY_ID);
    let icon = Image::from_bytes(tray_mark())?;
    #[cfg(target_os = "macos")]
    let builder = builder.icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.icon(icon);
    builder
        .tooltip(tray_tooltip())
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
            if let Some(window) = menu_window(&id) {
                let _ = windows::open(app, window);
            } else {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = act(&app, app.state::<AppState>(), &id).await {
                        app.dialog()
                            .message(error)
                            .title(crate::build_info::display_name())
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
            // `TrayState::read` recomputes the keep-awake contract from the same
            // owner-catalog projection before projecting the state, so this
            // tick's acquire/release is reflected in the tooltip and menu.
            let next = TrayState::read(&app).await;
            if previous.as_ref() != Some(&next) {
                previous = Some(next.clone());
                let main = app.clone();
                let _ = app.run_on_main_thread(move || {
                    if let Some(tray) = main.tray_by_id(TRAY_ID) {
                        if let Ok(menu) = menu(&main, &next) {
                            let _ = tray.set_menu(Some(menu));
                            let _ = tray.set_tooltip(Some(next.tooltip()));
                            #[cfg(target_os = "macos")]
                            let _ = tray.set_title(next.status_title());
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
            detail: None,
            capabilities: Vec::new(),
            app_server: None,
        }
    }

    /// Indexes of every "Refresh agents" row, so a duplicated or missing row
    /// fails loudly instead of matching the first occurrence only.
    fn refresh_row_indexes(entries: &[AgentEntry]) -> Vec<usize> {
        entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match entry {
                AgentEntry::Item { id, .. } if id == "refresh" => Some(index),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn empty_agents_show_disabled_placeholder_and_refresh() {
        let entries = agent_entries(&[], true);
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
        assert_eq!(refresh_row_indexes(&entries), vec![1]);
        assert!(should_inline_agents(&[]));
    }

    #[test]
    fn one_agent_keeps_its_row_then_appends_a_single_refresh_row() {
        let source = sample_source("only", "dsh", "ready", true);
        let entries = agent_entries(std::slice::from_ref(&source), true);
        assert_eq!(
            entries,
            vec![
                AgentEntry::Check {
                    id: "unshare:only".to_owned(),
                    label: "dsh · only".to_owned(),
                    enabled: true,
                    checked: true,
                },
                AgentEntry::Item {
                    id: "refresh".to_owned(),
                    label: "Refresh agents".to_owned(),
                    enabled: true,
                },
            ],
            "discovering one agent must not drop the refresh row"
        );
        assert_eq!(refresh_row_indexes(&entries), vec![1]);
        assert!(should_inline_agents(std::slice::from_ref(&source)));
    }

    #[test]
    fn five_agents_keep_their_rows_then_append_a_single_refresh_row() {
        let sources: Vec<_> = (0..4)
            .map(|i| sample_source(&format!("p{i}"), "dsh", "ready", true))
            .chain(std::iter::once(sample_source(
                "p4",
                "codex",
                "needsSetup",
                false,
            )))
            .collect();
        let expected_agents: Vec<AgentEntry> = (0..4)
            .map(|i| AgentEntry::Check {
                id: format!("unshare:p{i}"),
                label: format!("dsh · p{i}"),
                enabled: true,
                checked: true,
            })
            .chain(std::iter::once(AgentEntry::Item {
                id: "share:p4".to_owned(),
                label: "codex · p4 · Install plugin…".to_owned(),
                enabled: true,
            }))
            .collect();
        let entries = agent_entries(&sources, true);
        assert_eq!(
            &entries[..sources.len()],
            expected_agents.as_slice(),
            "agent rows keep their ids, labels, enabled and checked flags"
        );
        assert_eq!(
            entries.last(),
            Some(&AgentEntry::Item {
                id: "refresh".to_owned(),
                label: "Refresh agents".to_owned(),
                enabled: true,
            }),
            "the submenu branch must also end with the refresh row"
        );
        assert_eq!(refresh_row_indexes(&entries), vec![sources.len()]);
        assert!(!should_inline_agents(&sources));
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

        let entries = agent_entries(&five, true);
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
            if id == "share:p4" && label.ends_with("Install plugin…")
        ));
    }
}

#[cfg(test)]
mod harness_tests {
    use std::sync::Arc;

    use super::*;
    use crate::test_support::{enrolled_standalone_app, standalone_app};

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
            detail: None,
            capabilities: Vec::new(),
            app_server: None,
        }
    }

    fn view() -> TrayState {
        TrayState {
            standalone: false,
            standalone_bound: false,
            signed_in: false,
            waiting: false,
            can_reopen_browser: false,
            email: None,
            cloud_status: "disabled".to_string(),
            debug_environment: None,
            launch_at_login: false,
            prevent_sleep: false,
            sleep_guard_active: false,
            sources: Vec::new(),
            devices: Vec::new(),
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
        assert!(state.tooltip().starts_with(&format!(
            "{} · Standalone",
            crate::build_info::display_name()
        )));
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
    fn tooltip_reports_every_canonical_cloud_state() {
        let mut state = view();
        state.signed_in = true;
        for (cloud, expected) in [
            ("ready", "Connected"),
            ("connecting", "Connecting"),
            ("degraded", "Reconnecting"),
            ("stopped", "Relay offline"),
            ("disabled", "Relay offline"),
        ] {
            state.cloud_status = cloud.to_string();
            let tooltip = state.tooltip();
            assert!(
                tooltip.starts_with(&format!(
                    "{} · {expected}",
                    crate::build_info::display_name()
                )),
                "Cloud state {cloud:?} must not be reported as a connection in progress: {tooltip}"
            );
        }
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
    fn tooltip_only_claims_awake_while_the_assertion_is_held() {
        let mut state = view();
        state.standalone = true;
        assert!(!state.tooltip().contains("awake"));
        state.sleep_guard_active = true;
        assert!(state.tooltip().starts_with(&format!(
            "{} · Standalone · awake",
            crate::build_info::display_name()
        )));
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
        let entries = agent_entries(&[conflict, unstable, setup, enabled, disabled], true);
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
                id: "share:setup".to_string(),
                label: "codex · setup · Install plugin…".to_string(),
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
        assert!(
            !read.standalone_bound,
            "an un-enrolled Standalone Hub has no bound self-hosted server"
        );
        assert!(
            !read.allow_sharing(),
            "sharing waits for a bound self-hosted server"
        );
        assert!(!read.signed_in);
        assert!(!read.waiting);
        assert!(read.sources.is_empty());
        assert!(read.devices.is_empty());
        assert_eq!(
            read.debug_environment.is_some(),
            crate::service::allow_environment_selection()
        );
        assert!(read.tooltip().starts_with(&format!(
            "{} · Standalone",
            crate::build_info::display_name()
        )));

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
        assert!(
            !waiting.allow_sharing(),
            "a Cloud session that is signing in keeps sharing paused"
        );
    }

    #[tokio::test]
    async fn tray_actions_refresh_ignore_unknown_ids_and_open_no_windows() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        act(&app.handle(), state.clone(), "refresh").await.unwrap();
        act(&app.handle(), state.clone(), "not-an-action")
            .await
            .unwrap();
        act(&app.handle(), state.clone(), "unknown:target")
            .await
            .unwrap();
        // The removed Codex connect action is just an unknown action now:
        // it must be ignored without opening any window.
        act(&app.handle(), state.clone(), "connect:public-codex")
            .await
            .unwrap();
        assert!(app.handle().get_webview_window("settings").is_none());
        assert!(app.handle().get_webview_window("pairing").is_none());
        assert!(app.handle().get_webview_window("advanced").is_none());
        // Without a relay the owner view is unavailable, and the action says so.
        let error = act(&app.handle(), state.clone(), "disconnect:missing")
            .await
            .unwrap_err();
        assert_eq!(error, "The Host relay is unavailable.");
    }

    #[tokio::test]
    async fn tray_share_and_unshare_toggle_the_discovered_source() {
        use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
        let (app, _runtime) = enrolled_standalone_app().await;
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
        let runtime = crate::test_support::start_runtime(&app).await;
        assert_eq!(
            runtime.snapshot().cloud.state,
            whalerein_hub::runtime::CloudState::Connecting,
            "a signed-in Cloud launch must not project Disabled while its session is validated"
        );
        let read = TrayState::read(&app.handle()).await;
        assert!(read.signed_in);
        assert_eq!(read.email.as_deref(), Some("owner@example.test"));
        assert_eq!(read.cloud_status, "connecting");
        assert!(!read.standalone);
        // A signed-in Cloud Hub whose relay is still validating/enrolling is
        // connecting, not offline: the tray must not show the macOS alert mark
        // or tell the owner the relay is offline before a failure is real.
        assert_eq!(
            read.status_title(),
            None,
            "a signed-in Cloud Hub validating its session must not show the alert mark"
        );
        assert!(read.tooltip().contains("Connecting"), "{}", read.tooltip());
        assert!(
            !read.tooltip().contains("Relay offline"),
            "{}",
            read.tooltip()
        );
        assert!(
            read.allow_sharing(),
            "a signed-in Cloud Hub can change sharing"
        );
    }

    #[tokio::test]
    async fn tray_read_knows_when_the_standalone_server_is_bound() {
        let (app, _runtime) = enrolled_standalone_app().await;
        let read = TrayState::read(&app.handle()).await;
        assert!(read.standalone);
        assert!(read.standalone_bound);
        assert!(
            read.allow_sharing(),
            "a bound Standalone Hub can change sharing"
        );
    }

    #[test]
    fn agent_entries_show_disabled_setup_rows() {
        let mut setup = sample_source("setup", "dsh", "needsSetup", false);
        setup.can_toggle = false;
        assert_eq!(
            agent_entries(&[setup], true),
            vec![
                AgentEntry::Item {
                    id: "share:setup".to_string(),
                    label: "dsh · setup · Install plugin…".to_string(),
                    enabled: false,
                },
                AgentEntry::Item {
                    id: "refresh".to_string(),
                    label: "Refresh agents".to_string(),
                    enabled: true,
                },
            ]
        );
    }

    #[tokio::test]
    async fn refresh_agents_row_id_is_the_one_the_event_dispatcher_handles() {
        // The planner and `act` must agree on a single id: unknown ids are a
        // silent no-op, so a renamed row would stop refreshing without failing.
        let source = sample_source("refresh-target", "dsh", "ready", true);
        let entries = agent_entries(std::slice::from_ref(&source), true);
        let refresh = entries
            .iter()
            .find(|entry| {
                matches!(entry, AgentEntry::Item { label, .. } if label == "Refresh agents")
            })
            .expect("refresh row");
        let AgentEntry::Item { id, label, enabled } = refresh else {
            unreachable!("the row was matched as an item above");
        };
        assert_eq!(
            (id.as_str(), label.as_str(), *enabled),
            ("refresh", "Refresh agents", true)
        );

        // Without the Hub runtime the refresh handler surfaces the startup
        // error, while the unknown-id branch ignores the event. That
        // difference is what proves the row reaches the refresh handler.
        let app = crate::test_support::MockApp::new();
        assert!(act(&app.handle(), app.state(), id).await.is_err());
        assert!(act(&app.handle(), app.state(), "not-an-action")
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn tray_retry_without_an_account_is_a_no_op() {
        let app = crate::test_support::MockApp::new();
        app.configure(crate::service::Mode::Cloud, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        act(&app.handle(), app.state(), "retry").await.unwrap();
    }

    #[tokio::test]
    async fn tray_keep_awake_action_toggles_and_persists_the_setting() {
        let (app, _runtime) = standalone_app().await;
        let state = app.state();
        assert!(!state.service_settings().prevent_sleep);

        act(&app.handle(), state.clone(), "prevent-sleep")
            .await
            .unwrap();
        assert!(state.service_settings().prevent_sleep);
        // This Hub is not enrolled, so the toggle must not hold an assertion.
        assert!(!state.sleep_guard_active());

        act(&app.handle(), state.clone(), "prevent-sleep")
            .await
            .unwrap();
        assert!(!state.service_settings().prevent_sleep);
    }

    #[tokio::test]
    async fn keep_awake_toggle_does_not_revert_a_disconnect_in_flight() {
        // A held relay makes the transport real. The in-flight disconnect
        // window itself is created by the test-only `hold_disconnect` gate:
        // the disconnect persists the cleared profile and then parks before
        // stopping the transport, independent of how fast shutdown interrupts
        // a handshake.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let held = tokio::spawn(async move {
            let mut accepted_tx = Some(accepted_tx);
            let mut sockets = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                if let Some(tx) = accepted_tx.take() {
                    let _ = tx.send(());
                }
                sockets.push(socket);
            }
        });

        let app = crate::test_support::MockApp::new();
        app.configure(crate::service::Mode::Standalone, None);
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        let profile = crate::test_support::standalone_profile(&format!("ws://{address}/v1/ws"));
        state
            .connect_standalone_server(app.handle(), profile, None)
            .await
            .expect("bind the stalled profile");

        // Wait until the relay task is really inside the stalled handshake.
        tokio::time::timeout(Duration::from_secs(5), accepted_rx)
            .await
            .expect("the relay entered its connect attempt")
            .expect("accept task stays alive");

        // Park the disconnect after the cleared profile is persisted.
        let gate = state.hold_disconnect().await;
        let disconnect_handle = app.handle();
        let disconnect = tokio::spawn(async move {
            let state = disconnect_handle.state::<AppState>();
            state
                .disconnect_standalone_server(disconnect_handle.clone())
                .await
        });

        // Wait for the persisted profile to be cleared while the call is still
        // awaiting the old relay: memory still reports the bound profile.
        tokio::time::timeout(Duration::from_secs(5), state.wait_disconnect_persisted())
            .await
            .expect("disconnect persisted the cleared profile");
        let persisted_mid_flight = crate::service::load_config(&app.state_dir())
            .unwrap()
            .unwrap();
        assert!(persisted_mid_flight.standalone.is_none());
        assert!(
            state.service_settings().standalone.is_some(),
            "the disconnect is still awaiting the stalled relay"
        );

        // The owner clicks "Keep awake while sharing" in the tray while the
        // disconnect is in flight. The toggle serializes behind the held
        // service-op lock instead of racing the cleared selection.
        let toggle = tokio::spawn({
            let handle = app.handle();
            async move {
                let state = handle.state::<crate::state::AppState>();
                act(&handle, state, "prevent-sleep").await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !toggle.is_finished(),
            "the keep-awake toggle must wait behind the in-flight disconnect"
        );
        drop(gate);
        disconnect.await.unwrap().expect("disconnect completes");
        toggle.await.unwrap().unwrap();

        let settings = state.service_settings();
        let persisted = crate::service::load_config(&app.state_dir())
            .unwrap()
            .unwrap();
        assert_eq!(settings.mode, "standalone");
        assert!(
            settings.standalone.is_none(),
            "the selected mode is disconnected"
        );
        assert!(
            settings.prevent_sleep,
            "the keep-awake choice survives the concurrent disconnect"
        );
        assert!(
            persisted.standalone.is_none(),
            "the persisted selection must stay disconnected instead of reverting to the old server"
        );
        assert!(persisted.prevent_sleep);
        held.abort();
    }
}

#[cfg(test)]
mod menu_plan_tests {
    use super::*;

    fn plan_lines(nodes: &[MenuNode], depth: usize) -> Vec<String> {
        let mut lines = Vec::new();
        for node in nodes {
            let pad = "  ".repeat(depth);
            match node {
                MenuNode::Item { id, label, enabled } => {
                    lines.push(format!("{pad}item {id} | {label} | {enabled}"))
                }
                MenuNode::Check {
                    id,
                    label,
                    enabled,
                    selected,
                } => lines.push(format!(
                    "{pad}check {id} | {label} | {enabled} | {selected}"
                )),
                MenuNode::Separator => lines.push(format!("{pad}separator")),
                MenuNode::Submenu {
                    label,
                    enabled,
                    children,
                } => {
                    lines.push(format!("{pad}submenu {label} | {enabled}"));
                    lines.extend(plan_lines(children, depth + 1));
                }
            }
        }
        lines
    }

    fn source(id: &str, product: &str, status: &str, remote: bool) -> SourceView {
        SourceView {
            id: id.to_string(),
            product: product.to_string(),
            label: format!("{product} · {id}"),
            agent_id: None,
            profile: Some(id.to_string()),
            clients: 0,
            conflict: false,
            status: status.to_string(),
            remote_enabled: remote,
            can_toggle: true,
            detail: None,
            capabilities: Vec::new(),
            app_server: None,
        }
    }

    fn view() -> TrayState {
        TrayState {
            standalone: false,
            standalone_bound: false,
            signed_in: false,
            waiting: false,
            can_reopen_browser: false,
            email: None,
            cloud_status: "disabled".to_string(),
            debug_environment: None,
            launch_at_login: false,
            prevent_sleep: false,
            sleep_guard_active: false,
            sources: Vec::new(),
            devices: Vec::new(),
        }
    }

    /// Indexes of every "Refresh agents" row in a flattened plan, at any depth.
    fn refresh_rows(lines: &[String]) -> Vec<usize> {
        lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                (line.trim_start() == "item refresh | Refresh agents | true").then_some(index)
            })
            .collect()
    }

    #[test]
    fn empty_sources_keep_the_placeholder_then_one_refresh_row() {
        let state = view();
        let lines = plan_lines(&menu_plan(&state), 0);
        let header = lines
            .iter()
            .position(|line| line == "item agents-header | Agents | false")
            .expect("inline agents header");
        assert_eq!(
            lines[header + 1..header + 4],
            [
                "item agents-empty | No local agents found | false",
                "item refresh | Refresh agents | true",
                "separator",
            ]
        );
        assert_eq!(refresh_rows(&lines), vec![header + 2]);
        assert!(!lines.iter().any(|line| line == "submenu Agents | true"));
    }

    #[test]
    fn one_agent_stays_inline_and_ends_with_one_refresh_row() {
        let mut state = view();
        state.sources = vec![source("a", "dsh", "ready", true)];
        let lines = plan_lines(&menu_plan(&state), 0);
        let header = lines
            .iter()
            .position(|line| line == "item agents-header | Agents | false")
            .expect("inline agents header");
        assert_eq!(
            lines[header + 1..header + 4],
            [
                "check unshare:a | dsh · a | false | true",
                "item refresh | Refresh agents | true",
                "separator",
            ]
        );
        assert_eq!(refresh_rows(&lines), vec![header + 2]);
        assert!(!lines.iter().any(|line| line == "submenu Agents | true"));
    }

    #[test]
    fn standalone_plan_has_pairing_devices_debug_and_autostart() {
        let mut state = view();
        state.standalone = true;
        state.standalone_bound = true;
        state.devices = vec![
            Device {
                id: "d1".to_string(),
                name: "Laptop".to_string(),
                connected: true,
                paired: true,
            },
            Device {
                id: "d2".to_string(),
                name: "Old & slow".to_string(),
                connected: false,
                paired: false,
            },
        ];
        state.debug_environment = Some("staging".to_string());
        state.launch_at_login = true;
        // Production keeps the login-item row and ordering; the debug test
        // binary models prod/preview through the channel-aware plan.
        let lines = plan_lines(
            &menu_plan_for(&state, crate::build_info::BuildChannel::Prod),
            0,
        );
        assert_eq!(
            lines,
            vec![
                "item settings | Open Hub… | true",
                "item advanced | Advanced… | true",
                "item open-logs | Open Logs Folder | true",
                "separator",
                "item pairing | Pair a device… | true",
                "separator",
                "item agents-header | Agents | false",
                "item agents-empty | No local agents found | false",
                "item refresh | Refresh agents | true",
                "separator",
                "submenu Devices (1) | true",
                "  submenu Laptop | true",
                "    item disconnect:d1 | Disconnect | true",
                "    item revoke:d1 | Revoke… | true",
                "  submenu Old & slow | true",
                "    item disconnect:d2 | Disconnect | false",
                "  item disconnect-all | Disconnect all… | true",
                &format!(
                    "submenu {} | false",
                    crate::build_info::environment_menu_label()
                ),
                "  check environment:production | Production | true | false",
                "  check environment:staging | Staging | true | true",
                "  check environment:local | Local | true | false",
                "check autostart | Launch at login | true | true",
                "check prevent-sleep | Keep awake while sharing | true | false",
                "separator",
                &format!(
                    "item quit | {} | true",
                    crate::build_info::quit_menu_label()
                ),
            ]
        );
    }

    #[test]
    fn keep_awake_toggle_sits_next_to_autostart_and_follows_the_setting() {
        let mut state = view();
        let prod = crate::build_info::BuildChannel::Prod;
        let lines = plan_lines(&menu_plan_for(&state, prod), 0);
        let autostart = lines
            .iter()
            .position(|line| line.starts_with("check autostart"))
            .expect("autostart row");
        assert_eq!(
            lines[autostart + 1],
            "check prevent-sleep | Keep awake while sharing | true | false"
        );

        state.prevent_sleep = true;
        let lines = plan_lines(&menu_plan_for(&state, prod), 0);
        assert!(
            lines
                .iter()
                .any(|line| line == "check prevent-sleep | Keep awake while sharing | true | true"),
            "the checked state follows the setting: {lines:?}"
        );
    }

    #[test]
    fn production_and_preview_plans_keep_launch_at_login() {
        for channel in [
            crate::build_info::BuildChannel::Prod,
            crate::build_info::BuildChannel::Preview,
        ] {
            let mut state = view();
            state.launch_at_login = true;
            let lines = plan_lines(&menu_plan_for(&state, channel), 0);
            assert!(
                lines
                    .iter()
                    .any(|line| line == "check autostart | Launch at login | true | true"),
                "{channel:?} keeps its own login item row: {lines:?}"
            );
            let autostart = lines
                .iter()
                .position(|line| line.starts_with("check autostart"))
                .expect("autostart row");
            assert_eq!(
                lines[autostart + 1],
                "check prevent-sleep | Keep awake while sharing | true | false"
            );
        }
    }

    #[test]
    fn dev_build_hides_launch_at_login_so_it_cannot_replace_prod_autostart() {
        let mut state = view();
        state.launch_at_login = true;
        let lines = plan_lines(&menu_plan(&state), 0);
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("check autostart") || line.contains("Launch at login")),
            "the dev build must not offer Launch at login: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "check prevent-sleep | Keep awake while sharing | true | false"),
            "the unrelated keep-awake row stays: {lines:?}"
        );
    }

    #[test]
    fn waiting_and_signed_in_plans_follow_the_session_state() {
        let mut waiting = view();
        waiting.waiting = true;
        waiting.can_reopen_browser = true;
        let lines = plan_lines(&menu_plan(&waiting), 0);
        assert_eq!(
            lines[4..7],
            [
                "item waiting | Waiting for browser… | false",
                "item reopen-browser | Reopen browser… | true",
                "item cancel-sign-in | Cancel sign-in | true",
            ]
        );

        let mut signed_in = view();
        signed_in.signed_in = true;
        signed_in.email = Some("owner@example.test".to_string());
        signed_in.cloud_status = "connecting".to_string();
        let lines = plan_lines(&menu_plan(&signed_in), 0);
        assert_eq!(
            lines[4..8],
            [
                "item account | owner@example.test | false",
                "item sign-out | Sign out… | true",
                "item connection | Connecting… | false",
                "item retry | Retry now | true",
            ]
        );

        signed_in.cloud_status = "degraded".to_string();
        let lines = plan_lines(&menu_plan(&signed_in), 0);
        assert_eq!(lines[6], "item connection | Reconnecting… | false");

        signed_in.cloud_status = "stopped".to_string();
        let lines = plan_lines(&menu_plan(&signed_in), 0);
        assert_eq!(lines[6], "item connection | Relay offline | false");

        signed_in.cloud_status = "ready".to_string();
        let lines = plan_lines(&menu_plan(&signed_in), 0);
        assert_eq!(
            lines[4..6],
            [
                "item account | owner@example.test | false",
                "item sign-out | Sign out… | true",
            ]
        );

        let mut anonymous = view();
        anonymous.signed_in = true;
        anonymous.cloud_status = "ready".to_string();
        let lines = plan_lines(&menu_plan(&anonymous), 0);
        assert_eq!(lines[4], "item account | Signed in | false");
    }

    #[test]
    fn signed_out_plan_and_many_agents_use_a_submenu() {
        let mut state = view();
        state.sources = vec![
            source("a", "dsh", "ready", true),
            source("b", "dsh", "off", false),
            source("c", "codex", "needsSetup", false),
            source("d", "dsh", "notRunning", false),
            source("e", "other", "unsupported", false),
        ];
        let lines = plan_lines(&menu_plan(&state), 0);
        assert_eq!(lines[4], "item sign-in | Sign in with browser… | true");
        let agents = lines
            .iter()
            .position(|line| line == "submenu Agents | true")
            .expect("agents submenu");
        assert_eq!(
            lines[agents + 1..agents + 6],
            [
                "  check unshare:a | dsh · a | false | true",
                "  check share:b | dsh · b | false | false",
                "  item share:c | codex · c · Install plugin… | false",
                "  check share:d | dsh · d | false | false",
                "  check share:e | other · e | false | false",
            ]
        );
        // Five agents exceed `INLINE_AGENT_LIMIT`, so the refresh row is the
        // last child of the submenu rather than a top-level row.
        assert_eq!(lines[agents + 6], "  item refresh | Refresh agents | true");
        assert_eq!(lines[agents + 7], "submenu Devices (0) | false");
        assert_eq!(refresh_rows(&lines), vec![agents + 6]);
        assert!(!lines
            .iter()
            .any(|line| line == "item agents-header | Agents | false"));
        assert!(lines
            .iter()
            .any(|line| line == "submenu Devices (0) | false"));
    }

    #[test]
    fn signed_in_cloud_plan_enables_agent_sharing() {
        let mut state = view();
        state.signed_in = true;
        state.email = Some("owner@example.test".to_string());
        state.sources = vec![
            source("a", "dsh", "ready", true),
            source("b", "dsh", "off", false),
        ];
        let lines = plan_lines(&menu_plan(&state), 0);
        assert!(lines
            .iter()
            .any(|line| line.contains("check unshare:a | dsh · a | true | true")));
        assert!(lines
            .iter()
            .any(|line| line.contains("check share:b | dsh · b | true | false")));
    }

    #[test]
    fn unenrolled_standalone_pauses_agent_sharing_until_bound() {
        // TrayState::read maps an un-enrolled Standalone Hub to
        // `standalone = true, standalone_bound = false`; sharing stays paused
        // symmetrically until a self-hosted server is bound.
        let mut state = view();
        state.standalone = true;
        state.sources = vec![
            source("legacy", "dsh", "ready", true),
            source("off", "dsh", "off", false),
        ];
        let lines = plan_lines(&menu_plan(&state), 0);
        assert!(
            lines
                .iter()
                .any(|line| line == "item pairing | Pair a device… | false"),
            "an un-enrolled Standalone Hub cannot mint pairing invitations: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "check share:off | dsh · off | false | false"),
            "an un-enrolled Standalone Hub must pause sharing: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "check unshare:legacy | dsh · legacy | false | true"),
            "an un-enrolled Standalone Hub must pause checked rows too: {lines:?}"
        );
    }

    #[test]
    fn bound_standalone_enables_agent_sharing() {
        let mut state = view();
        state.standalone = true;
        state.standalone_bound = true;
        state.sources = vec![
            source("a", "dsh", "ready", true),
            source("b", "dsh", "off", false),
        ];
        let lines = plan_lines(&menu_plan(&state), 0);
        assert!(lines
            .iter()
            .any(|line| line == "check unshare:a | dsh · a | true | true"));
        assert!(lines
            .iter()
            .any(|line| line == "check share:b | dsh · b | true | false"));
    }

    #[test]
    fn plan_marks_conflicts_unstable_identity_and_disabled_switches() {
        let mut conflict = source("conflict", "dsh", "ready", false);
        conflict.conflict = true;
        let unstable = source("unstable", "dsh", "identityUnstable", false);
        let mut setup = source("setup", "codex", "needsSetup", false);
        setup.can_toggle = false;
        let mut state = view();
        state.sources = vec![conflict, unstable, setup];
        let lines = plan_lines(&menu_plan(&state), 0);
        let agents = lines
            .iter()
            .position(|line| line == "item agents-header | Agents | false")
            .expect("inline agents");
        assert_eq!(
            lines[agents + 1..agents + 4],
            [
                "item warning:conflict | dsh · conflict (profile conflict) | false",
                "item warning:unstable | dsh · unstable (profile identity unavailable) | false",
                "item share:setup | codex · setup · Install plugin… | false",
            ]
        );
    }

    #[test]
    fn initial_menu_tooltip_mark_and_window_routing_are_stable() {
        assert_eq!(
            plan_lines(&initial_menu_plan(), 0),
            [
                "item settings | Open Hub… | true".to_string(),
                format!(
                    "item quit | {} | true",
                    crate::build_info::quit_menu_label()
                ),
            ]
        );
        assert_eq!(tray_tooltip(), crate::build_info::display_name());
        let mark = Image::from_bytes(tray_mark()).unwrap();
        assert!(mark.width() > 0);
        assert_eq!(mark.width(), mark.height());
        assert!(matches!(
            menu_window("settings"),
            Some(WindowKind::Settings)
        ));
        assert!(matches!(
            menu_window("advanced"),
            Some(WindowKind::Advanced)
        ));
        assert!(matches!(menu_window("pairing"), Some(WindowKind::Pairing)));
        assert!(menu_window("share:x").is_none());
        assert_eq!(escape_label("Pair A & B"), "Pair A && B");
    }

    #[test]
    fn status_title_surfaces_active_faults_only() {
        // Signed-out Cloud and unbound Standalone are normal unconfigured states.
        let mut state = view();
        assert_eq!(state.status_title(), None);

        state.standalone = true;
        state.standalone_bound = false;
        assert_eq!(state.status_title(), None);

        // Connected Cloud with healthy shared agent stays quiet.
        state.standalone = false;
        state.signed_in = true;
        state.cloud_status = "ready".to_owned();
        state.sources = vec![source("default", "dsh", "ready", true)];
        assert_eq!(state.status_title(), None);

        // Relay fault while signed in surfaces an alert mark.
        state.cloud_status = "degraded".to_owned();
        assert_eq!(state.status_title().as_deref(), Some(" !"));

        // Shared agent conflict or unstable identity surfaces an alert mark.
        state.cloud_status = "ready".to_owned();
        state.sources[0].conflict = true;
        assert_eq!(state.status_title().as_deref(), Some(" !"));
        state.sources[0].remote_enabled = false;
        assert_eq!(
            state.status_title(),
            None,
            "unshared local faults stay quiet in the menu bar"
        );
        state.sources[0].remote_enabled = true;
        state.sources[0].conflict = false;
        state.sources[0].status = "identityUnstable".to_owned();
        assert_eq!(state.status_title().as_deref(), Some(" !"));
    }
}

#[cfg(test)]
mod read_tests {
    use super::*;
    use crate::test_support::INSTALLATION;

    fn credential(relay: &str) -> whalerein_hub::cloud::RelayCredential {
        whalerein_hub::cloud::RelayCredential {
            ws_url: relay.to_string(),
            username: "host".to_string(),
            password: "fixture".to_string(),
            node_id: "node".to_string(),
            incarnation: "1".to_string(),
            authority_public_key: "A".repeat(43),
            access_origin: "https://access.example".to_string(),
            issuer: "https://cloud.example".to_string(),
            workspace_id: "ws".to_string(),
            region: "local".to_string(),
            service: "service".to_string(),
            environment: "local".to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "op".to_string(),
        }
    }

    #[tokio::test]
    async fn tray_state_reads_paired_devices_without_live_channels() {
        let app = crate::test_support::MockApp::new();
        let hub =
            whalerein_hub::Hub::open(whalerein_hub::HubConfig::new(app.state_dir().join("host")))
                .expect("hub");
        hub.set_authority(
            whalerein_hub::AuthorityId::cloud("acct", "ws").expect("authority"),
            whalerein_hub::ServiceMode::Cloud,
        )
        .expect("authority binding");
        let identity =
            std::sync::Arc::new(whalerein_hub::transport::crypto::HostIdentity::generate());
        let runtime = crate::runtime::Runtime::start_async(
            hub.clone(),
            identity,
            Some(credential("ws://127.0.0.1:1")),
            INSTALLATION,
            None,
            crate::runtime::ServiceSelection::cloud(false),
        )
        .await;
        app.state().set_runtime(runtime);
        let paired = whalerein_hub::transport::crypto::HostIdentity::generate();
        hub.admit_paired_device(
            &whalerein_hub::DeviceId::parse("phone").expect("device id"),
            paired.public_key(),
        )
        .expect("paired device");
        let view = TrayState::read(&app.handle()).await;
        assert!(!view.standalone);
        assert_eq!(view.devices.len(), 1);
        assert_eq!(view.devices[0].id, "phone");
        assert!(view.devices[0].paired);
        assert!(!view.devices[0].connected);
        assert_eq!(view.live_count(), 0);
    }

    #[tokio::test]
    async fn tray_read_projects_the_owner_catalog_once_per_tick() {
        use std::sync::Arc;
        use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
        let (app, runtime) = crate::test_support::enrolled_standalone_app().await;
        let state = app.state();
        state
            .hub()
            .unwrap()
            .register_adapter(Arc::new(SyntheticAdapter::new(vec![
                SyntheticInstanceSpec::new(
                    "synthetic-catalog",
                    "Synthetic · catalog",
                    "synthetic-catalog-fingerprint",
                    whalerein_hub::StoreKind::Isolated,
                ),
            ])))
            .unwrap();
        commands::source_views(state.inner()).await.unwrap();
        state
            .toggle_owner_agent("synthetic-catalog", true)
            .await
            .unwrap();

        let hub = runtime.hub();
        let before = hub.owner_catalog_reads();
        let read = TrayState::read(&app.handle()).await;
        let projections = hub.owner_catalog_reads() - before;

        // One projection feeds the keep-awake contract, the canonical runtime
        // snapshot, the owner labels and the source rows.
        assert_eq!(
            projections, 1,
            "one tray read must project the owner catalog once, not once per consumer"
        );
        assert_eq!(
            read.sources.len(),
            1,
            "source rows still come from discovery"
        );
        assert!(read.sources[0].label.contains("Synthetic · catalog"));
        assert_eq!(
            read.sources[0].agent_id.as_deref(),
            Some(read.sources[0].id.as_str()),
            "a registered source keeps its public Agent id"
        );
        assert!(read.sources[0].remote_enabled);
        assert!(read.tooltip().contains("1 shared"), "{}", read.tooltip());
        assert!(!read.sleep_guard_active, "keep-awake is off by default");
    }

    #[tokio::test]
    async fn owner_view_shares_one_catalog_between_runtime_and_device_labels() {
        let (app, runtime) = crate::test_support::enrolled_standalone_app().await;
        let hub = runtime.hub();
        let before = hub.owner_catalog_reads();
        let owner = app.state().owner_view().expect("owner view");
        assert_eq!(
            hub.owner_catalog_reads() - before,
            1,
            "the Settings owner snapshot must not project the catalog once for sources and again for device labels"
        );
        assert_eq!(owner.runtime.schema_version, 2);
        assert!(owner.paired_devices.is_empty());
        assert!(owner.clients.is_empty());
    }
}
