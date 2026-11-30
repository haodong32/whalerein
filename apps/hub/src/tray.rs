//! Native macOS menu-bar / Windows notification-area entry point.

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};

use crate::windows::{self, WindowKind};

/// A small generated mark; the tray never depends on a bundled image asset.
fn tray_icon() -> Image<'static> {
    const SIZE: u32 = 22;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as i32 - (SIZE as i32 / 2);
            let dy = y as i32 - (SIZE as i32 / 2);
            let inside = dx * dx + dy * dy <= 81;
            let ring = (dx * dx + dy * dy) >= 49;
            let alpha = if inside { 255 } else { 0 };
            // Monochrome template-friendly mark: transparent outside a ring.
            let value = if ring { 255u8 } else { 120u8 };
            rgba.extend_from_slice(&[value, value, value, alpha]);
        }
    }
    Image::new_owned(rgba, SIZE, SIZE)
}

pub fn install(app: &AppHandle) -> tauri::Result<()> {
    let settings = MenuItem::with_id(app, "settings", "Open Settings…", true, None::<&str>)?;
    let pairing = MenuItem::with_id(app, "pairing", "Pair a device…", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit WhaleRein Hub", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&settings, &pairing, &separator, &quit])?;

    TrayIconBuilder::with_id("whalerein-hub")
        .icon_templated(tray_icon())
        .tooltip("WhaleRein Hub")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "settings" => {
                let _ = windows::open(app, WindowKind::Settings);
            }
            "pairing" => {
                let _ = windows::open(app, WindowKind::Pairing);
            }
            "quit" => {
                if let Some(state) = app.try_state::<crate::state::AppState>() {
                    state.shutdown();
                }
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let _ = windows::open(tray.app_handle(), WindowKind::Settings);
            }
        })
        .build(app)?;
    Ok(())
}
