//! OpenCode adapter configuration helper.

use std::path::PathBuf;

use whalerein_hub_app_server::AppServerConfig;

use crate::spec::OPENCODE_SPEC_REF;

/// Hub adapter configuration for one OpenCode installation.
///
/// `bundle_dir` is the directory holding the packaged
/// `whalerein-opencode-app-server.mjs` (Tauri resource `opencode-app-server`).
/// The home directory defaults to the OpenCode config directory; the product
/// binary defaults to `opencode`, and no package cache is used. Callers with a
/// Hub-owned state directory should chain `.with_restart_marker_dir(...)` so
/// restart fences persist across Hub restarts without touching OpenCode's
/// plugin auto-load directory.
pub fn config(bundle_dir: impl Into<PathBuf>) -> AppServerConfig {
    AppServerConfig::new(OPENCODE_SPEC_REF, bundle_dir)
}
