//! On-demand utility windows.
//!
//! A window owns only its WebView. Closing it destroys the WebView and leaves
//! the Hub service and every independent agent process untouched.

use tauri::image::Image;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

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
            Self::Settings => "WhaleRein Hub",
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

pub fn open(app: &AppHandle, kind: WindowKind) -> Result<(), String> {
    open_route(app, kind, kind.hash())
}

pub(crate) fn open_codex_setup(app: &AppHandle, id: &str) -> Result<(), String> {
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

fn open_route(app: &AppHandle, kind: WindowKind, route: &str) -> Result<(), String> {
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

pub fn close(app: &AppHandle, label: &str) -> Result<(), String> {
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
