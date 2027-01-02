//! DSH product specification for the generic App Server adapter engine.
//!
//! Everything DSH-specific — package/manifest identity, profile layout,
//! runtime directory, CLI invocation, capability map, pipe names and install
//! hooks — lives here so `host/adapters/app-server` stays product-agnostic.

use std::path::{Path, PathBuf};

use whalerein_hub::OperationKind;
use whalerein_hub_app_server::installer::package_present;
use whalerein_hub_app_server::spec::{
    always_available, always_supported, default_valid_profile_id, default_valid_profile_name,
    BundleDependency, BundleLayout, InstallHooks, InstallStrategy, ProductSpec,
};

/// The legacy bridge package that must be removed before installing the App
/// Server plugin.
const LEGACY_PACKAGES: &[&str] = &["@whalerein/hub-dsh-bridge"];

/// The shared protocol kit the plugin imports at runtime. A cached install is
/// added through the profile plugin manager, so the kit has to be staged into
/// the prepared bundle's `node_modules`.
const APP_SERVER_KIT: BundleDependency = BundleDependency {
    package: "@whalerein/app-server-kit",
    sources: &[
        "node_modules/@whalerein/app-server-kit",
        "../app-server-kit",
    ],
    files: &["package.json", "index.js"],
    directories: &[("src", "js")],
};

/// DSH plugin bundle layout.
const DSH_BUNDLE_LAYOUT: BundleLayout = BundleLayout {
    files: &["index.js", "package.json", "cordis.patch.yml", "icon.svg"],
    directories: &[("src", "js"), ("locale", "json")],
    dependencies: &[APP_SERVER_KIT],
};

const DSH_OPERATION_MAP: &[(&str, OperationKind)] = &[
    ("session.list", OperationKind::ListSessions),
    ("session.create", OperationKind::CreateSession),
    ("session.history", OperationKind::ReadHistory),
    ("session.state", OperationKind::ReadState),
    ("session.wait_ids", OperationKind::Wait),
    ("session.watch", OperationKind::Watch),
    ("session.send", OperationKind::Send),
    ("session.cancel", OperationKind::Interrupt),
    ("session.fork", OperationKind::Fork),
    ("model.list", OperationKind::ListModels),
    ("model.read", OperationKind::ReadModel),
    ("model.select", OperationKind::SetModel),
    ("approval.decide", OperationKind::Approve),
    ("question.answer", OperationKind::AnswerQuestion),
    ("queue.read", OperationKind::QueueList),
    ("queue.update", OperationKind::QueueEdit),
    ("queue.update", OperationKind::QueueRemove),
    ("queue.update", OperationKind::QueuePromote),
    ("attachment.open", OperationKind::AttachmentOpen),
    ("attachment.pull", OperationKind::AttachmentPull),
    ("attachment.close", OperationKind::AttachmentClose),
    ("commands.list", OperationKind::ListComposerCommands),
];

/// Methods that participate in bulk transport when `rpc.bulk` is advertised.
const DSH_BULK_METHODS: &[&str] = &[
    "session.state",
    "session.send",
    "queue.read",
    "queue.update",
];

/// Mutations that must carry the incarnation fence.
const DSH_FENCED_METHODS: &[&str] = &[
    "session.send",
    "session.cancel",
    "session.fork",
    "model.select",
    "queue.update",
    "approval.decide",
    "question.answer",
    "question.cancel",
];

const DSH_INSTALL_HOOKS: InstallHooks = InstallHooks {
    find_audit_id,
    install_cache_prefix: "app-server-",
    restart_marker_prefix: "restart-",
    legacy_conflict,
    valid_profile_name: default_valid_profile_name,
    valid_profile_id: default_valid_profile_id,
    minimum_version: no_minimum_version,
    offline_command: Some(offline_plugin_command),
    is_offline_miss,
    command_failure,
};

pub const DSH_SPEC: ProductSpec = ProductSpec {
    product: "dsh",
    display_name: "DSH",
    endpoint_label: "DSH bridge",
    // RFC v1 wire projection. It is the handshake/projection id, not the
    // product-specific `session.message_reply` evidence projection.
    projection: "whalerein/app-server/v1",
    home_envs: &["DSH_HOME"],
    home_dir_name: ".dsh",
    home_resolver: None,
    profiles_dir: "profiles",
    runtime_dir_name: "dsh",
    runtime_envs: &["DSH_APP_SERVER_RUN_DIR"],
    legacy_runtime_dirs,
    plugin_package: "@whalerein/dsh-app-server",
    plugin_protocol_key: "dshAppServerProtocol",
    plugin_protocol: 1,
    bundle_version: dsh_bundle_version,
    bundle_layout: &DSH_BUNDLE_LAYOUT,
    install: InstallStrategy::PackageManager,
    platform_supported: always_supported,
    binary_available: always_available,
    setup_candidate: None,
    legacy_packages: LEGACY_PACKAGES,
    executable_env: "DSH_HOME",
    executable: "dsh",
    plugin_command,
    ready_capability: "session.list",
    operation_map: DSH_OPERATION_MAP,
    bulk_methods: DSH_BULK_METHODS,
    fenced_methods: DSH_FENCED_METHODS,
    activity_channel: "session.activity",
    pipe_base: r"\\.\pipe\dsh-app-server-",
    pipe_executable_rel: "dsh-app-server-pipe.exe",
    install_hooks: &DSH_INSTALL_HOOKS,
};

/// `&'static` view of [`DSH_SPEC`] for adapter/config construction.
pub static DSH_SPEC_REF: &ProductSpec = &DSH_SPEC;

fn dsh_bundle_version() -> &'static str {
    env!("WHALEREIN_DSH_APP_SERVER_VERSION")
}

fn plugin_command(profile: &str, action: &str, package: &str) -> Vec<String> {
    match action {
        "add" => [
            "plugin",
            "--profile",
            profile,
            "add",
            "--prefer-offline",
            package,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        "remove" => [
            "plugin",
            "--profile",
            profile,
            "remove",
            "--offline",
            package,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        _ => ["plugin", "--profile", profile, action, package]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    }
}

fn offline_plugin_command(profile: &str, action: &str, package: &str) -> Vec<String> {
    match action {
        "add" => ["plugin", "--profile", profile, "add", "--offline", package]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        _ => plugin_command(profile, action, package),
    }
}

fn is_offline_miss(stdout: &str, stderr: &str) -> bool {
    const MISS_CODES: &[&str] = &[
        "ERR_PNPM_NO_OFFLINE_META",
        "ERR_PNPM_NO_OFFLINE_TARBALL",
        "ERR_PNPM_OFFLINE",
    ];
    MISS_CODES
        .iter()
        .any(|code| stdout.contains(code) || stderr.contains(code))
}

fn no_minimum_version() -> Option<&'static str> {
    None
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Runtime directories used by pre-upgrade DSH versions, scanned in addition
/// to the generic WhaleRein runtime directory.
fn legacy_runtime_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(home) = env_path("HOME") {
        dirs.push(home.join(".dsh-as"));
    }
    #[cfg(target_os = "linux")]
    if let Some(base) =
        env_path("XDG_RUNTIME_DIR").or_else(|| env_path("HOME").map(|home| home.join(".cache")))
    {
        dirs.push(base.join("dsh-as"));
    }
    #[cfg(windows)]
    if let Some(base) = env_path("LOCALAPPDATA")
        .or_else(|| env_path("USERPROFILE").map(|home| home.join("AppData").join("Local")))
    {
        dirs.push(base.join("dsh-app-server").join("run"));
    }
    dirs
}

fn legacy_conflict(profile: &Path) -> bool {
    LEGACY_PACKAGES
        .iter()
        .any(|package| package_present(profile, package) || bundle_declared(profile, package))
}

/// DSH profiles also declare Cordis bundles in `package.json`
/// (`dsh.profile.bundles`), which persists after the package files are gone.
fn bundle_declared(profile: &Path, package: &str) -> bool {
    let Ok(bytes) = std::fs::read(profile.join("package.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    manifest["dsh"]["profile"]["bundles"]
        .as_array()
        .is_some_and(|bundles| bundles.iter().any(|bundle| bundle == package))
}

/// Extract the package name from a pnpm/Cordis resolution failure.
fn find_audit_id(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (_, rest) = line.split_once("cannot resolve profile bundle \"")?;
        let (name, _) = rest.split_once('"')?;
        (!name.is_empty()
            && name.len() <= 214
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"@/._-".contains(&byte)))
        .then_some(name.to_owned())
    })
}

/// Turn a failed `dsh plugin` command into an actionable, redacted error.
fn command_failure(stdout: &str, stderr: &str) -> String {
    let output: Vec<&str> = stderr.lines().chain(stdout.lines()).collect();
    if let Some(name) = find_audit_id(stderr).or_else(|| find_audit_id(stdout)) {
        return format!(
            "DSH cannot load the profile plugin {name}. Restore that plugin in DSH, then retry App Server installation."
        );
    }
    if output
        .iter()
        .any(|line| line.contains("pnpm was not found"))
    {
        return "DSH could not find pnpm. Make pnpm available to this DSH installation and retry."
            .into();
    }
    if let Some(code) = output
        .iter()
        .flat_map(|line| line.split_whitespace())
        .find(|word| {
            word.starts_with("ERR_PNPM_")
                && word.len() <= 96
                && word
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        })
    {
        return format!(
            "DSH could not install the App Server ({code}). Check this profile in the DSH plugin manager and retry."
        );
    }
    "DSH could not install the App Server. Check this profile in the DSH plugin manager and retry."
        .into()
}

/// Build a [`whalerein_hub_app_server::spec::ProductInstallerSpec`] view.
pub fn installer_spec() -> whalerein_hub_app_server::ProductInstallerSpec {
    DSH_SPEC.installer()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsh_spec_carries_every_product_constant() {
        assert_eq!(DSH_SPEC.product, "dsh");
        assert_eq!(DSH_SPEC.display_name, "DSH");
        assert_eq!(DSH_SPEC.endpoint_label, "DSH bridge");
        assert_eq!(DSH_SPEC.plugin_package, "@whalerein/dsh-app-server");
        assert_eq!(DSH_SPEC.plugin_protocol_key, "dshAppServerProtocol");
        assert_eq!(DSH_SPEC.plugin_protocol, 1);
        assert_eq!(DSH_SPEC.executable, "dsh");
        assert_eq!(DSH_SPEC.executable_env, "DSH_HOME");
        assert_eq!(DSH_SPEC.ready_capability, "session.list");
        assert_eq!(DSH_SPEC.projection, "whalerein/app-server/v1");
        assert_eq!(DSH_SPEC.legacy_packages, LEGACY_PACKAGES);
        assert_eq!(DSH_SPEC.bundle_layout.files.len(), 4);
        assert_eq!(
            DSH_SPEC.bundle_layout.dependencies[0].package,
            "@whalerein/app-server-kit"
        );
        assert!(DSH_SPEC
            .operation_map
            .iter()
            .any(|(method, kind)| *method == "session.fork" && *kind == OperationKind::Fork));
        assert_eq!(
            (DSH_SPEC.bundle_version)(),
            env!("WHALEREIN_DSH_APP_SERVER_VERSION")
        );
        // Package-manager products keep their historical install/discovery
        // behaviour: no setup hook, no platform or binary gate.
        assert!(matches!(DSH_SPEC.install, InstallStrategy::PackageManager));
        assert!(DSH_SPEC.home_resolver.is_none());
        assert!(DSH_SPEC.setup_candidate.is_none());
        assert!((DSH_SPEC.platform_supported)());
        assert!((DSH_SPEC.binary_available)());
    }

    #[test]
    fn failed_bundle_resolution_is_redacted() {
        let error = command_failure(
            "Already up to date",
            concat!(
                "file:///private/fixture/dsh-app-boot/lib/index.js:1779\n",
                "throw new Error(`cannot resolve profile bundle ${packageName}`);\n",
                "Error: dsh: cannot resolve profile bundle \"whalerein-dsh\" from /private/fixture/profile\n",
            ),
        );
        assert!(error.contains("whalerein-dsh"));
        assert!(error.contains("Restore that plugin"));
        assert!(!error.contains("/private/fixture"));
    }

    #[test]
    fn pnpm_failures_are_classified_without_paths() {
        let error = command_failure(
            "ERR_PNPM_NO_PKG_MANIFEST file:///private/profile/package.json",
            "",
        );
        assert!(error.contains("ERR_PNPM_NO_PKG_MANIFEST"));
        assert!(!error.contains("/private/profile"));
        let missing = command_failure(
            "",
            "dsh: pnpm was not found; install pnpm and make it available on PATH.",
        );
        assert!(missing.contains("could not find pnpm"));
    }

    #[test]
    fn legacy_bundle_declaration_is_a_conflict_without_files() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("profiles").join("work");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            profile.join("package.json"),
            r#"{"dsh":{"profile":{"bundles":["@whalerein/hub-dsh-bridge"]}}}"#,
        )
        .unwrap();
        assert!(legacy_conflict(&profile));
        std::fs::write(profile.join("package.json"), "{}").unwrap();
        assert!(!legacy_conflict(&profile));
    }
}
