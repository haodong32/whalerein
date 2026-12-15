//! WhaleRein Hub native tray application entry point.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    whalerein_hub_app::run();
}
