//! On-demand utility windows.
//!
//! A window owns only its WebView. Closing it destroys the WebView and leaves
//! the Hub service and every independent agent process untouched.

use tauri::image::Image;
use tauri::{AppHandle, Emitter, Manager, Runtime, WebviewUrl, WebviewWindowBuilder};

#[cfg(feature = "preview")]
const WINDOW_ICON: &[u8] = include_bytes!("../icons/preview/128x128@2x.png");
#[cfg(not(feature = "preview"))]
const WINDOW_ICON: &[u8] = include_bytes!("../../../assets/brand/png/whalerein-icon-192.png");

#[derive(Clone, Copy)]
pub enum WindowKind {
    Settings,
    Pairing,
    Advanced,
}

impl WindowKind {
    fn label(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Pairing => "pairing",
            Self::Advanced => "advanced",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Settings => crate::build_info::display_name(),
            Self::Pairing => "Pair a device",
            Self::Advanced => "Advanced",
        }
    }

    fn hash(self) -> &'static str {
        match self {
            Self::Settings => "#/settings",
            Self::Pairing => "#/pairing",
            Self::Advanced => "#/advanced",
        }
    }

    fn size(self) -> (f64, f64) {
        match self {
            Self::Settings => (520.0, 580.0),
            Self::Pairing => (460.0, 560.0),
            Self::Advanced => (520.0, 580.0),
        }
    }
}

pub fn open<R: Runtime>(app: &AppHandle<R>, kind: WindowKind) -> Result<(), String> {
    open_route(app, kind, kind.hash())
}

pub(crate) fn open_codex_setup<R: Runtime>(app: &AppHandle<R>, id: &str) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(WindowKind::Settings.label()) {
        open(app, WindowKind::Settings)?;
        return window
            .emit("hub-connect-codex", id)
            .map_err(|error| error.to_string());
    }
    let mut encoded = tauri::Url::parse("https://localhost/").expect("static URL is valid");
    encoded.query_pairs_mut().append_pair("connectCodex", id);
    let route = format!(
        "{}?{}",
        WindowKind::Settings.hash(),
        encoded.query().unwrap_or_default()
    );
    open_route(app, WindowKind::Settings, &route)
}

fn open_route<R: Runtime>(app: &AppHandle<R>, kind: WindowKind, route: &str) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(kind.label()) {
        window.show().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
        return Ok(());
    }
    let (width, height) = kind.size();
    let builder = WebviewWindowBuilder::new(
        app,
        kind.label(),
        WebviewUrl::App(format!("index.html{route}").into()),
    )
    .title(kind.title())
    .inner_size(width, height)
    .min_inner_size(360.0, 480.0)
    .resizable(true);
    let builder = builder
        .icon(Image::from_bytes(WINDOW_ICON).map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())?;
    let window = builder
        .visible(true)
        .build()
        .map_err(|error| error.to_string())?;
    window.set_focus().map_err(|error| error.to_string())?;
    Ok(())
}

pub fn close<R: Runtime>(app: &AppHandle<R>, label: &str) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(label) {
        window.destroy().map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_and_advanced_are_separate_compact_windows() {
        assert_ne!(WindowKind::Settings.label(), WindowKind::Advanced.label());
        assert_eq!(WindowKind::Settings.size(), (520.0, 580.0));
        assert_eq!(WindowKind::Advanced.size(), (520.0, 580.0));
        assert_eq!(WindowKind::Advanced.hash(), "#/advanced");
    }
}

#[cfg(test)]
mod mock_window_tests {
    use super::*;
    use crate::test_support::MockApp;

    #[test]
    fn every_window_kind_has_a_stable_label_title_route_and_size() {
        for (kind, label, title, hash, size) in [
            (
                WindowKind::Settings,
                "settings",
                crate::build_info::display_name(),
                "#/settings",
                (520.0, 580.0),
            ),
            (
                WindowKind::Pairing,
                "pairing",
                "Pair a device",
                "#/pairing",
                (460.0, 560.0),
            ),
            (
                WindowKind::Advanced,
                "advanced",
                "Advanced",
                "#/advanced",
                (520.0, 580.0),
            ),
        ] {
            assert_eq!(kind.label(), label);
            assert_eq!(kind.title(), title);
            assert_eq!(kind.hash(), hash);
            assert_eq!(kind.size(), size);
        }
    }

    #[test]
    fn windows_open_once_focus_on_repeat_and_close_idempotently() {
        let app = MockApp::new();
        let handle = app.handle();

        open(&handle, WindowKind::Settings).expect("settings window");
        assert!(handle.get_webview_window("settings").is_some());
        // A second open reuses and focuses the existing window.
        open(&handle, WindowKind::Settings).expect("focus settings");
        open(&handle, WindowKind::Advanced).expect("advanced window");
        assert!(handle.get_webview_window("advanced").is_some());

        close(&handle, "advanced").expect("close advanced");
        // Closing again and closing a label that never existed both succeed so
        // a stale menu command is harmless.
        close(&handle, "advanced").expect("close again");
        close(&handle, "never-opened").expect("close unknown");
    }

    #[test]
    fn codex_setup_forwarding_prefers_the_open_settings_window() {
        let app = MockApp::new();
        let handle = app.handle();
        open(&handle, WindowKind::Settings).expect("settings window");
        open_codex_setup(&handle, "public-codex").expect("forwarded request");

        // Without a settings window the same request opens one on the setup route.
        let fresh = MockApp::new();
        let handle = fresh.handle();
        open_codex_setup(&handle, "public-codex").expect("setup window");
        assert!(handle.get_webview_window("settings").is_some());
    }
}
