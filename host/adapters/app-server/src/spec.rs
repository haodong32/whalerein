//! Product specification for the generic App Server adapter engine.
//!
//! The engine in this crate contains no product literals: every product
//! identity, path, manifest and capability constant is supplied here by a
//! product crate (for example the DSH adapter crate). Fields are static values or
//! function pointers so a `ProductSpec` can live in a `static`/`const` and be
//! shared by every adapter instance.

use std::path::{Path, PathBuf};

use whalerein_hub::OperationKind;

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

pub fn no_audit_id(_output: &str) -> Option<String> {
    None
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
        command_failure: generic_command_failure,
    };

    static SPEC: ProductSpec = ProductSpec {
        product: "sample",
        display_name: "Sample",
        endpoint_label: "Sample bridge",
        projection: "whalerein/sample/v1",
        home_envs: &["SAMPLE_HOME"],
        home_dir_name: ".sample",
        profiles_dir: "profiles",
        runtime_dir_name: "sample",
        runtime_envs: &["SAMPLE_RUN_DIR"],
        legacy_runtime_dirs: no_dirs,
        plugin_package: "@example/sample-plugin",
        plugin_protocol_key: "sampleProtocol",
        plugin_protocol: 1,
        bundle_version: sample_version,
        bundle_layout: &LAYOUT,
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
