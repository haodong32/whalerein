//! On-demand utility windows.
//!
//! A window owns only its WebView. Closing it destroys the WebView and leaves
//! the Hub service and every independent agent process untouched.

use tauri::image::Image;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

/// A valid 128x128 RGBA window icon. The bundled application icon is a
/// compressed PNG and cannot be passed to the runtime as raw RGBA.
fn window_icon() -> Image<'static> {
    const SIZE: u32 = 128;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as i32 - (SIZE as i32 / 2);
            let dy = y as i32 - (SIZE as i32 / 2);
            let inside = dx * dx + dy * dy <= 3600;
            let ring = (dx * dx + dy * dy) >= 2500;
            let alpha = if inside { 255 } else { 0 };
            let value = if ring { 255u8 } else { 120u8 };
            rgba.extend_from_slice(&[value, value, value, alpha]);
        }
    }
    Image::new_owned(rgba, SIZE, SIZE)
}

#[derive(Clone, Copy)]
pub enum WindowKind {
    Settings,
    Pairing,
}

impl WindowKind {
    fn label(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Pairing => "pairing",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Settings => "WhaleRein Hub",
            Self::Pairing => "Pair a device",
        }
    }

    fn hash(self) -> &'static str {
        match self {
            Self::Settings => "#/settings",
            Self::Pairing => "#/pairing",
        }
    }

    fn size(self) -> (f64, f64) {
        match self {
            Self::Settings => (760.0, 680.0),
            Self::Pairing => (460.0, 560.0),
        }
    }
}

pub fn open(app: &AppHandle, kind: WindowKind) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(kind.label()) {
        window.show().map_err(|error| error.to_string())?;
        window.set_focus().map_err(|error| error.to_string())?;
        return Ok(());
    }
    let (width, height) = kind.size();
    let builder =
        WebviewWindowBuilder::new(app, kind.label(), WebviewUrl::App("index.html".into()))
            .title(kind.title())
            .inner_size(width, height)
            .min_inner_size(360.0, 480.0)
            .resizable(true);
    let builder = builder
        .icon(window_icon())
        .map_err(|error| error.to_string())?;
    let window = builder
        .visible(true)
        .build()
        .map_err(|error| error.to_string())?;
    // Route the shared SPA to the requested window without a second bundle.
    window
        .eval(format!("window.location.hash = '{}'", kind.hash()))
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
