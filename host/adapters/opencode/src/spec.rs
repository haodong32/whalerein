//! OpenCode product specification for the generic App Server adapter engine.
//!
//! OpenCode loads external plugins from `<config>/opencode/plugin(s)/`, so the
//! WhaleRein plugin is installed as one self-contained `.mjs` file instead of a
//! per-profile package. Everything product-specific — identity, home
//! resolution, runtime directory, the file install shape, capability map and
//! the platform/binary gate — lives here; the engine stays product-agnostic.

use std::path::PathBuf;

use whalerein_hub::OperationKind;
use whalerein_hub_app_server::spec::{
    default_valid_profile_id, default_valid_profile_name, executable_on_path,
    generic_command_failure, never_offline_miss, no_audit_id, no_legacy_conflict,
    no_minimum_version, BundleLayout, FileInstallSpec, InstallHooks, InstallStrategy, ProductSpec,
    SetupCandidate,
};

/// Bundled single-file plugin artifact (the built resource in the Hub bundle).
pub const OPENCODE_PLUGIN_FILE: &str = "whalerein-opencode-app-server.mjs";

/// Installed plugin file name inside `<config>/opencode/plugins/`.
///
/// The OpenCode plugin loader discovers `.ts`/`.js` modules but not `.mjs`, so
/// the built `.mjs` artifact is installed under a `.js` name (its content is
/// unchanged self-contained ESM).
pub const OPENCODE_INSTALLED_FILE: &str = "whalerein-opencode-app-server.js";

/// Install path relative to the OpenCode config directory (`$XDG_CONFIG_HOME/opencode`).
pub const OPENCODE_INSTALL_RELATIVE_PATH: &str = "plugins/whalerein-opencode-app-server.js";

/// First-line metadata marker parsed by Rust without executing the plugin.
pub const OPENCODE_VERSION_MARKER: &str = "// whalerein-plugin ";

/// Synthetic profile name of the single installation-wide setup row.
pub const OPENCODE_SETUP_PROFILE: &str = "opencode";

/// User-visible label of the setup row.
pub const OPENCODE_SETUP_LABEL: &str = "OpenCode";

/// Environment override for the `opencode` binary probe (test seam and manual
/// verification). A non-empty value names the binary path to probe.
pub const OPENCODE_BIN_ENV: &str = "WHALEREIN_OPENCODE_BIN";

/// Environment override for the macOS `OpenCode.app` bundle probe. When unset,
/// `/Applications/OpenCode.app` and `$HOME/Applications/OpenCode.app` are
/// probed; an empty value disables the bundle probe (for hermetic tests).
pub const OPENCODE_APP_ENV: &str = "WHALEREIN_OPENCODE_APP";

/// The bundled plugin artifact is one file; package-manager staging does not
/// apply, so the bundle layout stays empty.
const OPENCODE_BUNDLE_LAYOUT: BundleLayout = BundleLayout {
    files: &[],
    directories: &[],
    dependencies: &[],
};

/// Global plugin file install shape.
const OPENCODE_FILE_INSTALL: FileInstallSpec = FileInstallSpec {
    bundle_relative_file: OPENCODE_PLUGIN_FILE,
    install_relative_path: OPENCODE_INSTALL_RELATIVE_PATH,
    version_marker: OPENCODE_VERSION_MARKER,
};

const OPENCODE_INSTALL_HOOKS: InstallHooks = InstallHooks {
    find_audit_id: no_audit_id,
    install_cache_prefix: "opencode-app-server-",
    restart_marker_prefix: "restart-",
    legacy_conflict: no_legacy_conflict,
    valid_profile_name: default_valid_profile_name,
    valid_profile_id: default_valid_profile_id,
    minimum_version: no_minimum_version,
    offline_command: None,
    is_offline_miss: never_offline_miss,
    command_failure: generic_command_failure,
};

/// Handshake capability to Hub operation mapping.
///
/// Only methods the OpenCode plugin implements are mapped; fork, queue,
/// and wait groups are deliberately absent.
const OPENCODE_OPERATION_MAP: &[(&str, OperationKind)] = &[
    ("session.list", OperationKind::ListSessions),
    ("session.create", OperationKind::CreateSession),
    ("session.history", OperationKind::ReadHistory),
    ("session.state", OperationKind::ReadState),
    ("session.watch", OperationKind::Watch),
    ("session.send", OperationKind::Send),
    ("session.cancel", OperationKind::Interrupt),
    ("session.message_reply", OperationKind::ReadMessageReply),
    ("model.list", OperationKind::ListModels),
    ("model.read", OperationKind::ReadModel),
    ("model.select", OperationKind::SetModel),
    ("approval.decide", OperationKind::Approve),
    ("question.answer", OperationKind::AnswerQuestion),
    ("attachment.open", OperationKind::AttachmentOpen),
    ("attachment.pull", OperationKind::AttachmentPull),
    ("attachment.close", OperationKind::AttachmentClose),
    ("commands.list", OperationKind::ListComposerCommands),
];

/// Methods eligible for bulk transport when the plugin advertises `rpc.bulk`.
///
/// Mirrors `BULK_METHODS` in `host/plugins/opencode-app-server/src/constants.js`
/// exactly: the plugin stages these three methods through bulk.
const OPENCODE_BULK_METHODS: &[&str] = &["session.state", "session.send", "session.history"];

/// Mutations carried with the incarnation fence.
const OPENCODE_FENCED_METHODS: &[&str] = &[
    "session.send",
    "session.cancel",
    "model.select",
    "approval.decide",
    "question.answer",
    "question.cancel",
];

/// OpenCode product spec.
pub const OPENCODE_SPEC: ProductSpec = ProductSpec {
    product: "opencode",
    display_name: "OpenCode",
    endpoint_label: "OpenCode bridge",
    // RFC v1 wire projection (handshake gate), not the product evidence
    // projection used by `session.message_reply`.
    projection: "whalerein/app-server/v1",
    // The global config directory is resolved by `home_resolver`; there is no
    // per-profile home fallback.
    home_envs: &[],
    home_dir_name: "",
    home_resolver: Some(opencode_config_dir),
    // File-copy products install once per installation, never per profile.
    profiles_dir: "profiles",
    runtime_dir_name: "opencode",
    // Only the generic `WHALEREIN_APP_SERVER_RUN_DIR` override applies.
    runtime_envs: &[],
    legacy_runtime_dirs: no_legacy_runtime_dirs,
    plugin_package: "@whalerein/opencode-app-server",
    plugin_protocol_key: "whalereinAppServerProtocol",
    plugin_protocol: 1,
    bundle_version: opencode_bundle_version,
    bundle_layout: &OPENCODE_BUNDLE_LAYOUT,
    install: InstallStrategy::FileCopy(&OPENCODE_FILE_INSTALL),
    platform_supported: unix_supported,
    binary_available: opencode_binary_available,
    setup_candidate: Some(opencode_setup_candidate),
    legacy_packages: &[],
    // The product CLI is never invoked for a file-copy install.
    executable_env: "",
    executable: "opencode",
    plugin_command: unused_plugin_command,
    ready_capability: "session.list",
    operation_map: OPENCODE_OPERATION_MAP,
    bulk_methods: OPENCODE_BULK_METHODS,
    fenced_methods: OPENCODE_FENCED_METHODS,
    activity_channel: "session.activity",
    // Windows is not supported (the kit's Windows transport needs the
    // DSH-branded native pipe helper), so no pipe names are configured.
    pipe_base: "",
    pipe_executable_rel: "",
    install_hooks: &OPENCODE_INSTALL_HOOKS,
};

/// `&'static` view of [`OPENCODE_SPEC`] for adapter/config construction.
pub static OPENCODE_SPEC_REF: &ProductSpec = &OPENCODE_SPEC;

fn opencode_bundle_version() -> &'static str {
    env!("WHALEREIN_OPENCODE_APP_SERVER_VERSION")
}

/// OpenCode's global config directory (`$XDG_CONFIG_HOME/opencode`, else
/// `$HOME/.config/opencode`, else `%USERPROFILE%\.config\opencode`).
fn opencode_config_dir() -> Option<PathBuf> {
    env_path("XDG_CONFIG_HOME")
        .map(|base| base.join("opencode"))
        .or_else(|| env_path("HOME").map(|home| home.join(".config").join("opencode")))
        .or_else(|| env_path("USERPROFILE").map(|home| home.join(".config").join("opencode")))
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// macOS and Linux are supported in this release; Windows is gated off.
fn unix_supported() -> bool {
    cfg!(unix)
}

/// Whether the `opencode` CLI or macOS `OpenCode.app` bundle is available on
/// this device.
fn opencode_binary_available() -> bool {
    if let Some(value) = std::env::var_os(OPENCODE_BIN_ENV) {
        if !value.is_empty() {
            return std::path::Path::new(&value).is_file();
        }
    }
    if executable_on_path("opencode") {
        return true;
    }
    macos_desktop_bundle_available()
}

#[cfg(target_os = "macos")]
fn macos_desktop_bundle_available() -> bool {
    const CLI_REL: &str = "Contents/Resources/opencode-cli";
    if let Some(value) = std::env::var_os(OPENCODE_APP_ENV) {
        return !value.is_empty() && PathBuf::from(value).join(CLI_REL).is_file();
    }
    let home_app = env_path("HOME").map(|home| home.join("Applications").join("OpenCode.app"));
    [Some(PathBuf::from("/Applications/OpenCode.app")), home_app]
        .into_iter()
        .flatten()
        .any(|bundle| bundle.join(CLI_REL).is_file())
}

#[cfg(not(target_os = "macos"))]
fn macos_desktop_bundle_available() -> bool {
    false
}

/// One installation-wide setup row so the owner can install the plugin before
/// OpenCode has ever run.
fn opencode_setup_candidate() -> Option<SetupCandidate> {
    Some(SetupCandidate {
        profile: OPENCODE_SETUP_PROFILE.to_string(),
        locator: opencode_config_dir()?,
        label: OPENCODE_SETUP_LABEL.to_string(),
    })
}

/// No legacy runtime directories: OpenCode has never shipped another layout.
fn no_legacy_runtime_dirs() -> Vec<PathBuf> {
    Vec::new()
}

/// File-copy products never run a plugin-manager command.
fn unused_plugin_command(_profile: &str, _action: &str, _package: &str) -> Vec<String> {
    Vec::new()
}
