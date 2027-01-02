//! Product specification for the generic App Server adapter engine.
//!
//! The engine in this crate contains no product literals: every product
//! identity, path, manifest and capability constant is supplied here by a
//! product crate (for example the DSH adapter crate). Fields are static values or
//! function pointers so a `ProductSpec` can live in a `static`/`const` and be
//! shared by every adapter instance.

use std::path::{Path, PathBuf};

use whalerein_hub::OperationKind;

/// One single-file plugin installed by copying it into the product home.
///
/// Products whose plugin is a single self-contained file (no package manager,
/// no profile `node_modules`) install through [`InstallStrategy::FileCopy`].
#[derive(Debug)]
pub struct FileInstallSpec {
    /// File name inside the bundle directory (the packaged resource).
    pub bundle_relative_file: &'static str,
    /// Destination path relative to the product home directory.
    pub install_relative_path: &'static str,
    /// Prefix of the first-line metadata marker carrying `version=<semver>`.
    pub version_marker: &'static str,
}

/// How a product installs its App Server plugin.
#[derive(Clone, Copy, Debug)]
pub enum InstallStrategy {
    /// Install/remove through the product's own per-profile plugin manager.
    PackageManager,
    /// Atomically copy one bundled file into the product home directory.
    FileCopy(&'static FileInstallSpec),
}

/// A product-level setup row shown when no live instance exists.
///
/// Products whose plugin is installed once for the whole installation (not per
/// profile) resolve their product home independently of a running process, so
/// they can offer setup even when nothing is live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupCandidate {
    /// Synthetic profile name used for installation and display.
    pub profile: String,
    /// Resolved product home directory (also the candidate locator).
    pub locator: PathBuf,
    /// User-visible label for the setup row.
    pub label: String,
}

/// Bundle files and directories staged for installation.
#[derive(Debug)]
pub struct BundleLayout {
    /// Files copied verbatim from the bundle root.
    pub files: &'static [&'static str],
    /// `(directory, extension)` pairs whose matching entries are copied.
    pub directories: &'static [(&'static str, &'static str)],
    /// Package dependencies staged next to the plugin inside `node_modules`.
    pub dependencies: &'static [BundleDependency],
}

/// One package dependency of the plugin bundle.
///
/// A locally added plugin bundle resolves its dependencies only through
/// `node_modules`, so a cached installation has to stage them itself. Source
/// directories are resolved relative to the bundle directory, highest
/// priority first (packaged resources may already nest the dependency).
#[derive(Debug)]
pub struct BundleDependency {
    /// Package name; also its directory path under `node_modules`.
    pub package: &'static str,
    /// Candidate package source directories, relative to the bundle directory.
    pub sources: &'static [&'static str],
    /// Files copied from the package root.
    pub files: &'static [&'static str],
    /// `(directory, extension)` pairs copied recursively.
    pub directories: &'static [(&'static str, &'static str)],
}

/// Function building CLI arguments for one plugin-manager invocation.
pub type PluginCommandFn = fn(profile: &str, action: &str, package: &str) -> Vec<String>;

/// Install-time hooks for behaviour that is genuinely product/Cordis specific.
#[derive(Debug)]
pub struct InstallHooks {
    /// Extract the package name a failed package-manager command complained
    /// about, if the output names one.
    pub find_audit_id: fn(&str) -> Option<String>,
    /// Prefix of the temporary staging directory created inside the cache.
    pub install_cache_prefix: &'static str,
    /// Prefix of the restart marker file created inside the cache.
    pub restart_marker_prefix: &'static str,
    /// Legacy packages that conflict with the current package for a profile.
    pub legacy_conflict: fn(&Path) -> bool,
    /// Profile name validation policy.
    pub valid_profile_name: fn(&str) -> bool,
    /// Profile id validation policy.
    pub valid_profile_id: fn(&str) -> bool,
    /// Optional minimum product version required by the plugin/protocol.
    pub minimum_version: fn() -> Option<&'static str>,
    /// Optional offline-first arguments for a plugin-manager command. When set,
    /// `add` tries these arguments first and falls back to `plugin_command`
    /// only when `is_offline_miss` reports a local cache miss.
    pub offline_command: Option<PluginCommandFn>,
    /// Whether a failed offline plugin-manager invocation failed solely due to
    /// an uncached dependency and should fall back to `plugin_command`.
    pub is_offline_miss: fn(stdout: &str, stderr: &str) -> bool,
    /// Turn a failed plugin-manager command into a redacted user-facing error.
    pub command_failure: fn(stdout: &str, stderr: &str) -> String,
}

/// The install-relevant projection of a [`ProductSpec`].
#[derive(Clone, Copy, Debug)]
pub struct ProductInstallerSpec {
    pub plugin_package: &'static str,
    pub plugin_protocol_key: &'static str,
    pub plugin_protocol: u64,
    pub bundle_layout: &'static BundleLayout,
    pub legacy_packages: &'static [&'static str],
    pub executable_env: &'static str,
    pub executable: &'static str,
    pub plugin_command: fn(profile: &str, action: &str, package: &str) -> Vec<String>,
    pub hooks: &'static InstallHooks,
}

/// A product that speaks the local App Server protocol.
///
/// All members are static: the engine treats a spec as immutable process-wide
/// configuration and never inspects it for a product name.
#[derive(Debug)]
pub struct ProductSpec {
    /// Product key exposed to Hub (`AgentAdapter::product_key`).
    pub product: &'static str,
    /// Display name used in labels and user-visible text.
    pub display_name: &'static str,
    /// Endpoint label reported to Hub.
    pub endpoint_label: &'static str,
    /// Projection id stamped on normalized history evidence.
    pub projection: &'static str,
    /// Environment variables naming App Server home, highest priority first.
    pub home_envs: &'static [&'static str],
    /// Default home directory name under the user's home directory.
    pub home_dir_name: &'static str,
    /// Product-specific home resolution. When present it replaces
    /// `home_envs`/`home_dir_name` for the default home.
    pub home_resolver: Option<fn() -> Option<PathBuf>>,
    /// Directory holding one subdirectory per profile.
    pub profiles_dir: &'static str,
    /// Product subdirectory name under the shared runtime root. The effective
    /// default runtime directory is `<root>/<runtime_dir_name>` where the root
    /// is the generic WhaleRein App Server directory for the current OS
    /// (macOS `~/.whalerein-as`, Linux `$XDG_RUNTIME_DIR|~/.cache/whalerein-as`,
    /// Windows `%LOCALAPPDATA%\whalerein-app-server\run`).
    pub runtime_dir_name: &'static str,
    /// Environment variables naming the runtime directory.
    pub runtime_envs: &'static [&'static str],
    /// Extra legacy runtime directories probed for stale endpoints.
    pub legacy_runtime_dirs: fn() -> Vec<PathBuf>,
    /// Package name installed into a profile.
    pub plugin_package: &'static str,
    /// Manifest key carrying the App Server protocol version.
    pub plugin_protocol_key: &'static str,
    /// Protocol version this crate implements for the product.
    pub plugin_protocol: u64,
    /// Bundled plugin version reported to the UI.
    pub bundle_version: fn() -> &'static str,
    /// Files and directories staged from the bundle on install.
    pub bundle_layout: &'static BundleLayout,
    /// How this product installs its plugin.
    pub install: InstallStrategy,
    /// Whether the product can run on this OS/build at all.
    pub platform_supported: fn() -> bool,
    /// Whether the product's native binary is available on this device.
    pub binary_available: fn() -> bool,
    /// Optional setup row offered when no live instance exists.
    pub setup_candidate: Option<fn() -> Option<SetupCandidate>>,
    /// Legacy packages that must be removed before installing.
    pub legacy_packages: &'static [&'static str],
    /// Environment variable exported to App Server CLI with the home path.
    pub executable_env: &'static str,
    /// Default product CLI executable name.
    pub executable: &'static str,
    /// Arguments for one plugin-manager invocation.
    pub plugin_command: fn(profile: &str, action: &str, package: &str) -> Vec<String>,
    /// Capability that proves the plugin is loaded and serving.
    pub ready_capability: &'static str,
    /// Handshake capability to Hub operation mapping.
    pub operation_map: &'static [(&'static str, OperationKind)],
    /// Methods eligible for bulk transport.
    pub bulk_methods: &'static [&'static str],
    /// Mutation methods that must carry the incarnation fence.
    pub fenced_methods: &'static [&'static str],
    /// Connection activity notification channel.
    pub activity_channel: &'static str,
    /// Windows named-pipe prefix.
    pub pipe_base: &'static str,
    /// Windows pipe helper executable name inside the bundle.
    pub pipe_executable_rel: &'static str,
    /// Install hooks.
    pub install_hooks: &'static InstallHooks,
}

impl ProductSpec {
    pub fn installer(&self) -> ProductInstallerSpec {
        ProductInstallerSpec {
            plugin_package: self.plugin_package,
            plugin_protocol_key: self.plugin_protocol_key,
            plugin_protocol: self.plugin_protocol,
            bundle_layout: self.bundle_layout,
            legacy_packages: self.legacy_packages,
            executable_env: self.executable_env,
            executable: self.executable,
            plugin_command: self.plugin_command,
            hooks: self.install_hooks,
        }
    }

    pub fn candidate_label(&self, profile: &str) -> String {
        format!("{} · {profile}", self.display_name)
    }
}

/// Default profile-name policy shared by products that do not override it.
pub fn default_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !matches!(name, "." | ".." | "node_modules")
        && !name.contains(['/', '\\', ':', '\0'])
}

/// Default profile-id policy shared by products that do not override it.
pub fn default_valid_profile_id(id: &str) -> bool {
    matches!(id.len(), 32 | 36 | 64)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        && id.bytes().any(|byte| byte.is_ascii_hexdigit())
}

/// Default install hook set for a product without legacy packages.
pub fn no_legacy_conflict(_profile: &Path) -> bool {
    false
}

pub fn no_minimum_version() -> Option<&'static str> {
    None
}

/// Default platform policy for products that run wherever Hub runs.
pub fn always_supported() -> bool {
    true
}

/// Default binary probe for products that do not gate on a native binary.
pub fn always_available() -> bool {
    true
}

pub fn no_audit_id(_output: &str) -> Option<String> {
    None
}

/// Default offline-miss predicate for products without an offline retry path.
pub fn never_offline_miss(_stdout: &str, _stderr: &str) -> bool {
    false
}

/// Whether `executable` is found on `PATH` (honouring `PATHEXT` on Windows).
pub fn executable_on_path(executable: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut extensions: Vec<String> = vec![String::new()];
    #[cfg(windows)]
    if let Some(pathext) = std::env::var_os("PATHEXT") {
        extensions.extend(
            std::env::split_paths(&pathext).filter_map(|value| value.to_str().map(str::to_owned)),
        );
    }
    std::env::split_paths(&path).any(|directory| {
        extensions
            .iter()
            .any(|extension| directory.join(format!("{executable}{extension}")).is_file())
    })
}

pub fn generic_command_failure(stdout: &str, stderr: &str) -> String {
    let detail = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("The product plugin command failed.");
    format!("The product plugin could not be installed: {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAYOUT: BundleLayout = BundleLayout {
        files: &["index.js"],
        directories: &[],
        dependencies: &[],
    };

    const HOOKS: InstallHooks = InstallHooks {
        find_audit_id: no_audit_id,
        install_cache_prefix: "staging-",
        restart_marker_prefix: "restart-",
        legacy_conflict: no_legacy_conflict,
        valid_profile_name: default_valid_profile_name,
        valid_profile_id: default_valid_profile_id,
        minimum_version: no_minimum_version,
        offline_command: None,
        is_offline_miss: never_offline_miss,
        command_failure: generic_command_failure,
    };

    static SPEC: ProductSpec = ProductSpec {
        product: "sample",
        display_name: "Sample",
        endpoint_label: "Sample bridge",
        projection: "whalerein/sample/v1",
        home_envs: &["SAMPLE_HOME"],
        home_dir_name: ".sample",
        home_resolver: Some(sample_home),
        profiles_dir: "profiles",
        runtime_dir_name: "sample",
        runtime_envs: &["SAMPLE_RUN_DIR"],
        legacy_runtime_dirs: no_dirs,
        plugin_package: "@example/sample-plugin",
        plugin_protocol_key: "sampleProtocol",
        plugin_protocol: 1,
        bundle_version: sample_version,
        bundle_layout: &LAYOUT,
        install: InstallStrategy::PackageManager,
        platform_supported: always_supported,
        binary_available: always_available,
        setup_candidate: None,
        legacy_packages: &["@example/legacy"],
        executable_env: "SAMPLE_HOME",
        executable: "sample",
        plugin_command: sample_command,
        ready_capability: "session.list",
        operation_map: &[],
        bulk_methods: &[],
        fenced_methods: &[],
        activity_channel: "session.activity",
        pipe_base: r"\\.\pipe\sample-",
        pipe_executable_rel: "sample-pipe.exe",
        install_hooks: &HOOKS,
    };

    fn no_dirs() -> Vec<PathBuf> {
        Vec::new()
    }

    fn sample_home() -> Option<PathBuf> {
        Some(PathBuf::from("/tmp/sample"))
    }

    fn sample_version() -> &'static str {
        "1.2.3"
    }

    fn sample_command(profile: &str, action: &str, package: &str) -> Vec<String> {
        vec![
            "plugin".into(),
            profile.into(),
            action.into(),
            package.into(),
        ]
    }

    #[test]
    fn a_spec_projects_its_install_view_without_product_literals() {
        let installer = SPEC.installer();
        assert_eq!(installer.plugin_package, "@example/sample-plugin");
        assert_eq!(installer.plugin_protocol_key, "sampleProtocol");
        assert_eq!(installer.plugin_protocol, 1);
        assert_eq!(installer.legacy_packages, &["@example/legacy"]);
        assert_eq!(installer.executable_env, "SAMPLE_HOME");
        assert_eq!(installer.executable, "sample");
        assert_eq!(
            (installer.plugin_command)("work", "add", "pkg"),
            ["plugin", "work", "add", "pkg"]
        );
        assert_eq!(SPEC.candidate_label("work"), "Sample · work");
        assert_eq!((SPEC.bundle_version)(), "1.2.3");
        assert_eq!(
            (SPEC.home_resolver.unwrap())(),
            Some(PathBuf::from("/tmp/sample"))
        );
        assert!(matches!(SPEC.install, InstallStrategy::PackageManager));
        assert!((SPEC.platform_supported)());
        assert!((SPEC.binary_available)());
        assert!(SPEC.setup_candidate.is_none());
    }

    #[test]
    fn file_install_strategy_carries_the_absolute_install_shape() {
        const FILE: FileInstallSpec = FileInstallSpec {
            bundle_relative_file: "sample.mjs",
            install_relative_path: "plugins/sample.mjs",
            version_marker: "// sample-plugin ",
        };
        let strategy = InstallStrategy::FileCopy(&FILE);
        let InstallStrategy::FileCopy(file) = strategy else {
            panic!("file strategy");
        };
        assert_eq!(file.bundle_relative_file, "sample.mjs");
        assert_eq!(file.install_relative_path, "plugins/sample.mjs");
        assert_eq!(file.version_marker, "// sample-plugin ");
        let setup = SetupCandidate {
            profile: "sample".into(),
            locator: PathBuf::from("/tmp/sample"),
            label: "Sample".into(),
        };
        assert_eq!(setup.profile, "sample");
        assert_eq!(setup.locator, PathBuf::from("/tmp/sample"));
        assert_eq!(setup.label, "Sample");
    }

    #[test]
    fn executable_probe_reports_files_on_path() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("sample-binary");
        std::fs::write(&executable, b"#!/bin/sh\n").unwrap();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let joined = std::env::join_paths(
            std::iter::once(directory.path().to_path_buf()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        // The probe reads the process environment; setting it here keeps the
        // test hermetic because it only widens PATH by one temporary directory.
        // Safety: the test restores PATH immediately after the probe.
        let saved = std::env::var_os("PATH");
        std::env::set_var("PATH", &joined);
        let found = executable_on_path("sample-binary");
        let missing = executable_on_path("sample-binary-does-not-exist");
        match saved {
            Some(value) => std::env::set_var("PATH", value),
            None => std::env::remove_var("PATH"),
        }
        assert!(found);
        assert!(!missing);
    }

    #[test]
    fn default_hooks_are_conservative() {
        assert!(!no_legacy_conflict(Path::new("/tmp/profile")));
        assert!(no_minimum_version().is_none());
        assert!(no_audit_id("anything").is_none());
        let failure = generic_command_failure("already up to date", "first line\nsecond line");
        assert_eq!(
            failure,
            "The product plugin could not be installed: first line"
        );
        assert_eq!(
            generic_command_failure("", ""),
            "The product plugin could not be installed: The product plugin command failed."
        );
    }

    #[test]
    fn profile_validators_cover_the_default_policy() {
        assert!(default_valid_profile_name("work"));
        for name in ["", ".", "..", "node_modules", "a/b", "a\\b", "a:b", "a\0b"] {
            assert!(!default_valid_profile_name(name), "{name}");
        }
        assert!(!default_valid_profile_name(&"a".repeat(256)));
        assert!(default_valid_profile_id(&"a".repeat(32)));
        assert!(default_valid_profile_id(
            "12345678-1234-1234-1234-123456789012"
        ));
        assert!(default_valid_profile_id(&"a".repeat(64)));
        for id in [
            "",
            "short",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert!(!default_valid_profile_id(id), "{id}");
        }
    }
}
