//! Discovery of the local Codex profile and explicitly configured endpoints.
//!
//! Discovery never installs, upgrades, starts or signs in a product. It reports
//! the binary/version it actually found, the resolved Codex home, explicitly
//! configured external endpoints and whether each configured endpoint is
//! reachable now.
//!
//! The default candidate is the user's own Codex profile (`$CODEX_HOME`, falling
//! back to `$HOME/.codex`). Attaching it lazily spawns
//! `codex app-server --listen stdio://` with that home, so no shared daemon and
//! no socket coordination is required.

use std::path::{Path, PathBuf};

use crate::identity::sha256_hex;
use crate::CodexAdapterConfig;

pub(crate) const LOCAL_DESCRIPTOR: &str = "local-stdio";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EndpointKind {
    /// The default lazily spawned stdio App Server over the user's Codex home.
    LocalStdio,
    /// Explicitly configured external Unix socket (WebSocket framing).
    ExternalUnix(PathBuf),
    /// Explicitly configured external TCP WebSocket endpoint.
    ExternalWs(String),
    /// Explicitly configured stdio child (documented equivalent transport).
    Stdio(PathBuf),
}

impl EndpointKind {
    pub(crate) fn descriptor(&self) -> String {
        match self {
            Self::LocalStdio => LOCAL_DESCRIPTOR.to_string(),
            Self::ExternalUnix(path) => format!("unix:{}", path.display()),
            Self::ExternalWs(url) => url.clone(),
            Self::Stdio(binary) => format!("stdio:{}", binary.display()),
        }
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::LocalStdio => None,
            Self::ExternalUnix(path) => Some(path),
            Self::Stdio(path) => Some(path),
            Self::ExternalWs(_) => None,
        }
    }
}

pub(crate) fn parse_descriptor(descriptor: &str) -> Option<EndpointKind> {
    if descriptor == LOCAL_DESCRIPTOR {
        return Some(EndpointKind::LocalStdio);
    }
    if let Some(path) = descriptor.strip_prefix("unix:") {
        return Some(EndpointKind::ExternalUnix(PathBuf::from(path)));
    }
    if descriptor.starts_with("ws://") {
        return Some(EndpointKind::ExternalWs(descriptor.to_string()));
    }
    if let Some(path) = descriptor.strip_prefix("stdio:") {
        return Some(EndpointKind::Stdio(PathBuf::from(path)));
    }
    None
}

/// Resolve the Codex home the local profile serves.
///
/// Priority: explicit adapter configuration, `$CODEX_HOME`, `$HOME/.codex`.
/// A relative or non-UTF-8 location is not a usable profile. The directory may
/// not exist yet (the user installed Codex but has not signed in); attachment
/// reports the login prompt instead of discovery hiding the profile.
pub(crate) fn resolve_codex_home(config: &CodexAdapterConfig) -> Option<PathBuf> {
    let candidate = config.codex_home.clone().or_else(|| {
        std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
    })?;
    usable_home(&candidate).then_some(candidate)
}

fn usable_home(path: &Path) -> bool {
    path.is_absolute() && path.to_str().is_some()
}

/// Whether the profile has been initialized (a `codex login`/Desktop run
/// created the home directory).
pub(crate) fn codex_home_ready(path: &Path) -> bool {
    path.is_dir()
}

/// Candidate executables in priority order. A deliberately configured path is
/// authoritative; other locations must not hide a compatible installation.
pub(crate) fn binary_candidates(config: &CodexAdapterConfig) -> Vec<PathBuf> {
    if let Some(path) = &config.binary {
        return path.is_file().then(|| path.clone()).into_iter().collect();
    }
    let names: &[&str] = if cfg!(windows) {
        &["codex.exe", "codex.cmd", "codex"]
    } else {
        &["codex"]
    };
    let mut paths = Vec::new();
    if let Some(binary) = std::env::var_os("WHALEREIN_CODEX_BINARY") {
        paths.push(binary.into());
    }
    if let Some(root) = resolve_codex_home(config) {
        paths.extend(names.iter().map(|name| root.join("bin").join(name)));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            paths.extend(names.iter().map(|name| directory.join(name)));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        for folder in [".local/bin", ".npm-global/bin", ".cargo/bin"] {
            paths.extend(names.iter().map(|name| home.join(folder).join(name)));
        }
    }
    paths.extend(
        [
            "/opt/homebrew/bin/codex",
            "/usr/local/bin/codex",
            "/usr/bin/codex",
        ]
        .into_iter()
        .map(PathBuf::from),
    );
    #[cfg(target_os = "macos")]
    paths.push(PathBuf::from(
        "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
    ));
    let mut seen = std::collections::HashSet::new();
    paths.retain(|path| path.is_file() && seen.insert(path.clone()));
    paths
}

/// Run `<binary> --version` with a bounded deadline. Returns the parsed release
/// string (`codex-cli 0.130.0` -> `0.130.0`). A hung or broken launcher yields
/// `None` rather than blocking discovery.
pub(crate) async fn probe_version(binary: &Path) -> Option<String> {
    match probe_version_once(binary).await {
        Some(version) => Some(version),
        // A loaded machine can fail one spawn or version read (EAGAIN,
        // transient interpreter stalls). The install probe is cached for
        // INSTALL_PROBE_TTL, so a single miss would otherwise report a missing
        // installation for the whole window. Retry once before giving up; a
        // healthy launcher answers immediately, and a broken one stays bounded
        // by the per-attempt deadline.
        None => probe_version_once(binary).await,
    }
}

async fn probe_version_once(binary: &Path) -> Option<String> {
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_version(&stdout)
}

pub(crate) fn parse_version(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.split_whitespace().last())
        .filter(|token| token.chars().any(|character| character.is_ascii_digit()))
        .map(|token| token.trim().to_string())
}

/// Numeric release triple, ignoring prerelease/build suffixes and a leading
/// `v`. The adapter accepts `0.130.0`, `0.130.0-beta`, and `v0.171.0`; it rejects
/// a token without a numeric release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Release {
    major: u64,
    minor: u64,
    patch: u64,
}

pub(crate) fn parse_release(version: &str) -> Option<Release> {
    let trimmed = version.trim();
    let trimmed = trimmed.strip_prefix('v').unwrap_or(trimmed);
    // SemVer prerelease and build metadata are not part of the ordering the
    // adapter needs: any prerelease of a supported release is accepted.
    let core = trimmed.split(['-', '+']).next().unwrap_or("").trim();
    let mut parts = core.split('.');
    let major = numeric(parts.next()?)?;
    // Missing trailing components default to zero (`0.130` -> 0.130.0); an
    // existing component that is not numeric makes the whole token invalid.
    let minor = match parts.next() {
        Some(component) => numeric(component)?,
        None => 0,
    };
    let patch = match parts.next() {
        Some(component) => numeric(component)?,
        None => 0,
    };
    Some(Release {
        major,
        minor,
        patch,
    })
}

fn numeric(part: &str) -> Option<u64> {
    let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() || digits.len() != part.len() {
        return None;
    }
    digits.parse().ok()
}

/// Whether `version` satisfies the adapter's minimum release gate.
pub(crate) fn version_supported(version: &str, minimum: &str) -> bool {
    let Some(version) = parse_release(version) else {
        return false;
    };
    let Some(minimum) = parse_release(minimum) else {
        return false;
    };
    version >= minimum
}

/// Explicit shared-store identifier. Never a raw path.
pub(crate) fn store_id_for(codex_home: &Path) -> String {
    let canonical = codex_home
        .canonicalize()
        .unwrap_or_else(|_| codex_home.to_path_buf());
    sha256_hex(&["whalerein/codex/store/v1", &canonical.to_string_lossy()])
}

/// Fast reachability probe for an explicitly configured endpoint. It opens the
/// transport but does not handshake, so it cannot prove identity; `attach` does.
/// The default local profile is not running until the Hub starts it, so it is
/// never reported as live.
pub(crate) async fn endpoint_reachable(kind: &EndpointKind) -> bool {
    match kind {
        EndpointKind::LocalStdio => false,
        EndpointKind::ExternalUnix(path) => {
            #[cfg(unix)]
            {
                matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_millis(300),
                        tokio::net::UnixStream::connect(path)
                    )
                    .await,
                    Ok(Ok(_))
                )
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                false
            }
        }
        EndpointKind::ExternalWs(url) => {
            let Some(address) = url.strip_prefix("ws://") else {
                return false;
            };
            matches!(
                tokio::time::timeout(
                    std::time::Duration::from_millis(300),
                    tokio::net::TcpStream::connect(address)
                )
                .await,
                Ok(Ok(_))
            )
        }
        EndpointKind::Stdio(binary) => binary.is_file(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_parse_to_endpoint_kinds() {
        assert_eq!(
            parse_descriptor("unix:/tmp/a.sock"),
            Some(EndpointKind::ExternalUnix(PathBuf::from("/tmp/a.sock")))
        );
        assert_eq!(
            parse_descriptor("ws://127.0.0.1:9000"),
            Some(EndpointKind::ExternalWs("ws://127.0.0.1:9000".into()))
        );
        assert_eq!(
            parse_descriptor("stdio:/usr/local/bin/codex"),
            Some(EndpointKind::Stdio(PathBuf::from("/usr/local/bin/codex")))
        );
        assert_eq!(
            parse_descriptor(LOCAL_DESCRIPTOR),
            Some(EndpointKind::LocalStdio)
        );
        assert_eq!(parse_descriptor("tcp://x"), None);
    }

    #[test]
    fn version_output_is_parsed() {
        assert_eq!(parse_version("codex-cli 0.130.0\n"), Some("0.130.0".into()));
        assert_eq!(parse_version("nonsense"), None);
    }

    #[test]
    fn store_id_is_not_a_raw_path() {
        let id = store_id_for(Path::new("/tmp/example-codex-home"));
        assert_eq!(id.len(), 64);
        assert!(!id.contains("example-codex-home"));
    }

    #[tokio::test]
    async fn missing_binary_does_not_probe() {
        let config = CodexAdapterConfig {
            binary: Some(PathBuf::from("/nonexistent/codex")),
            ..CodexAdapterConfig::default()
        };
        assert!(binary_candidates(&config).into_iter().next().is_none());
    }

    #[tokio::test]
    async fn reachability_fails_for_absent_socket() {
        let kind = EndpointKind::ExternalUnix(PathBuf::from("/tmp/whalerein-absent.sock"));
        assert!(!endpoint_reachable(&kind).await);
    }

    #[test]
    fn endpoint_kinds_render_descriptors_and_paths() {
        assert_eq!(EndpointKind::LocalStdio.descriptor(), LOCAL_DESCRIPTOR);
        assert_eq!(EndpointKind::LocalStdio.path(), None);
        let external = EndpointKind::ExternalUnix(PathBuf::from("/tmp/external.sock"));
        assert_eq!(external.descriptor(), "unix:/tmp/external.sock");
        assert_eq!(external.path(), Some(Path::new("/tmp/external.sock")));
        let ws = EndpointKind::ExternalWs("ws://127.0.0.1:9".into());
        assert_eq!(ws.descriptor(), "ws://127.0.0.1:9");
        assert_eq!(ws.path(), None);
        let stdio = EndpointKind::Stdio(PathBuf::from("/tmp/codex"));
        assert_eq!(stdio.descriptor(), "stdio:/tmp/codex");
        assert_eq!(stdio.path(), Some(Path::new("/tmp/codex")));
    }

    #[test]
    fn version_parsing_skips_lines_without_a_release_token() {
        assert_eq!(parse_version("codex-cli\n0.130.0\n"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("   \n"), None);
        assert_eq!(
            parse_version("codex-cli v0.130.0-beta"),
            Some("v0.130.0-beta".into())
        );
    }

    #[test]
    fn releases_are_compared_numerically_and_suffixes_are_tolerated() {
        assert_eq!(
            parse_release("0.130.0"),
            Some(Release {
                major: 0,
                minor: 130,
                patch: 0
            })
        );
        assert_eq!(
            parse_release("v0.171.0-alpha.13.2"),
            Some(Release {
                major: 0,
                minor: 171,
                patch: 0
            })
        );
        assert_eq!(
            parse_release("0.130"),
            Some(Release {
                major: 0,
                minor: 130,
                patch: 0
            })
        );
        assert_eq!(
            parse_release("1+local"),
            Some(Release {
                major: 1,
                minor: 0,
                patch: 0
            })
        );
        assert_eq!(parse_release("garbage"), None);
        assert_eq!(parse_release(""), None);
        assert_eq!(parse_release("0.x.0"), None);
        assert!(version_supported("0.130.0", "0.130.0"));
        assert!(version_supported("0.130.0-beta", "0.130.0"));
        assert!(version_supported("0.171.0-alpha.13.2", "0.130.0"));
        assert!(version_supported("v1.0.0", "0.130.0"));
        assert!(!version_supported("0.129.9", "0.130.0"));
        assert!(!version_supported("garbage", "0.130.0"));
    }

    fn write_script(path: &Path, body: &str) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        #[cfg(not(unix))]
        {
            std::fs::write(path, body).unwrap();
        }
    }

    #[cfg(unix)]
    struct EnvGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    /// Environment-mutating tests must not interleave when libtest runs with
    /// more than one thread.
    #[cfg(unix)]
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[cfg(unix)]
    impl EnvGuard {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn unset(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    #[cfg(unix)]
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn codex_home_prefers_config_then_environment_then_home() {
        let _serial = ENV_LOCK.lock().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let explicit = directory.path().join("explicit");
        let configured = CodexAdapterConfig {
            codex_home: Some(explicit.clone()),
            ..CodexAdapterConfig::default()
        };
        let _home = EnvGuard::set("HOME", directory.path());
        let _codex_home = EnvGuard::set("CODEX_HOME", directory.path().join("env-home"));
        assert_eq!(resolve_codex_home(&configured), Some(explicit));

        let config = CodexAdapterConfig::default();
        assert_eq!(
            resolve_codex_home(&config),
            Some(directory.path().join("env-home"))
        );
        let _codex_home = EnvGuard::unset("CODEX_HOME");
        assert_eq!(
            resolve_codex_home(&config),
            Some(directory.path().join(".codex"))
        );
        let _home = EnvGuard::unset("HOME");
        assert_eq!(resolve_codex_home(&config), None);
        // A relative home is not a usable profile.
        let relative = CodexAdapterConfig {
            codex_home: Some(PathBuf::from("relative/codex")),
            ..CodexAdapterConfig::default()
        };
        assert_eq!(resolve_codex_home(&relative), None);
    }

    #[test]
    fn an_uninitialized_codex_home_is_not_ready() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join(".codex");
        assert!(!codex_home_ready(&home));
        std::fs::create_dir(&home).unwrap();
        assert!(codex_home_ready(&home));
    }

    #[cfg(unix)]
    #[test]
    fn binary_lookup_prefers_config_then_env_then_path_then_common_roots() {
        let _serial = ENV_LOCK.lock().unwrap();
        // The resolved-home probe consults CODEX_HOME before HOME; isolate the
        // PATH/common-root scenarios from an inherited profile that ships its
        // own bin/codex entry.
        let _codex_home = EnvGuard::unset("CODEX_HOME");
        let directory = tempfile::tempdir().unwrap();
        let configured = directory.path().join("configured-codex");
        write_script(&configured, "#!/bin/sh\nexit 0\n");
        let config = CodexAdapterConfig {
            binary: Some(configured.clone()),
            ..CodexAdapterConfig::default()
        };
        assert_eq!(
            binary_candidates(&config).into_iter().next(),
            Some(configured.clone())
        );

        let missing = directory.path().join("missing-codex");
        let empty = directory.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let config = CodexAdapterConfig {
            binary: Some(missing.clone()),
            ..CodexAdapterConfig::default()
        };
        {
            let _binary = EnvGuard::unset("WHALEREIN_CODEX_BINARY");
            let _path = EnvGuard::set("PATH", &empty);
            let _home = EnvGuard::set("HOME", &empty);
            assert!(binary_candidates(&config).into_iter().next().is_none());
        }

        let from_env = directory.path().join("env-codex");
        write_script(&from_env, "#!/bin/sh\nexit 0\n");
        {
            let _binary = EnvGuard::set("WHALEREIN_CODEX_BINARY", &from_env);
            let _path = EnvGuard::set("PATH", &empty);
            let _home = EnvGuard::set("HOME", &empty);
            let config = CodexAdapterConfig::default();
            assert_eq!(
                binary_candidates(&config).into_iter().next(),
                Some(from_env.clone())
            );
        }

        // A missing override falls through to PATH discovery.
        let path_dir = directory.path().join("path-bin");
        std::fs::create_dir(&path_dir).unwrap();
        let on_path = path_dir.join("codex");
        write_script(&on_path, "#!/bin/sh\nexit 0\n");
        {
            let _binary = EnvGuard::set("WHALEREIN_CODEX_BINARY", &missing);
            let _path = EnvGuard::set("PATH", &path_dir);
            let _home = EnvGuard::set("HOME", &empty);
            let config = CodexAdapterConfig::default();
            assert_eq!(binary_candidates(&config).into_iter().next(), Some(on_path));
        }

        // With no PATH match the well-known install locations are probed.
        let home = directory.path().join("home");
        let local_bin = home.join(".local/bin");
        std::fs::create_dir_all(&local_bin).unwrap();
        let common = local_bin.join("codex");
        write_script(&common, "#!/bin/sh\nexit 0\n");
        {
            let _binary = EnvGuard::unset("WHALEREIN_CODEX_BINARY");
            let _path = EnvGuard::set("PATH", &empty);
            let _home = EnvGuard::set("HOME", &home);
            let config = CodexAdapterConfig::default();
            assert_eq!(binary_candidates(&config).into_iter().next(), Some(common));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn version_probe_reports_only_successful_releases() {
        let directory = tempfile::tempdir().unwrap();
        let good = directory.path().join("good-codex");
        write_script(&good, "#!/bin/sh\necho 'codex-cli 0.130.0'\n");
        assert_eq!(probe_version(&good).await, Some("0.130.0".into()));

        let failing = directory.path().join("failing-codex");
        write_script(&failing, "#!/bin/sh\nexit 3\n");
        assert_eq!(probe_version(&failing).await, None);

        let wordless = directory.path().join("wordless-codex");
        write_script(&wordless, "#!/bin/sh\necho 'no release here'\n");
        assert_eq!(probe_version(&wordless).await, None);

        assert_eq!(probe_version(&directory.path().join("absent")).await, None);
    }

    #[cfg(unix)]
    #[test]
    fn binary_lookup_uses_the_resolved_codex_home_bin_entry() {
        let _serial = ENV_LOCK.lock().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let home_bin = home.join(".codex/bin");
        std::fs::create_dir_all(&home_bin).unwrap();
        let home_codex = home_bin.join("codex");
        write_script(&home_codex, "#!/bin/sh\nexit 0\n");
        let empty = directory.path().join("empty");
        std::fs::create_dir(&empty).unwrap();

        let _binary = EnvGuard::unset("WHALEREIN_CODEX_BINARY");
        let _path = EnvGuard::set("PATH", &empty);
        let _codex_home = EnvGuard::unset("CODEX_HOME");
        let _home = EnvGuard::set("HOME", &home);
        let config = CodexAdapterConfig::default();
        assert_eq!(
            binary_candidates(&config).into_iter().next(),
            Some(home_codex),
            "binary discovery must probe the HOME-resolved Codex profile"
        );

        let custom = directory.path().join("custom");
        let custom_bin = custom.join("bin");
        std::fs::create_dir_all(&custom_bin).unwrap();
        let custom_codex = custom_bin.join("codex");
        write_script(&custom_codex, "#!/bin/sh\nexit 0\n");
        let _codex_home = EnvGuard::set("CODEX_HOME", &custom);
        assert_eq!(
            binary_candidates(&config).into_iter().next(),
            Some(custom_codex),
            "binary discovery must probe the CODEX_HOME-resolved profile"
        );
    }

    #[tokio::test]
    async fn reachability_covers_each_endpoint_kind() {
        let directory = tempfile::tempdir().unwrap();
        assert!(!endpoint_reachable(&EndpointKind::LocalStdio).await);
        assert!(
            !endpoint_reachable(&EndpointKind::ExternalUnix(
                directory.path().join("missing.sock")
            ))
            .await
        );

        #[cfg(unix)]
        {
            let socket = directory.path().join("live.sock");
            let _listener = tokio::net::UnixListener::bind(&socket).unwrap();
            assert!(endpoint_reachable(&EndpointKind::ExternalUnix(socket)).await);
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        assert!(endpoint_reachable(&EndpointKind::ExternalWs(format!("ws://{address}"))).await);
        assert!(!endpoint_reachable(&EndpointKind::ExternalWs("http://x".into())).await);
        assert!(!endpoint_reachable(&EndpointKind::ExternalWs("ws://127.0.0.1:1".into())).await);

        let binary = directory.path().join("codex");
        write_script(&binary, "#!/bin/sh\nexit 0\n");
        assert!(endpoint_reachable(&EndpointKind::Stdio(binary)).await);
        assert!(!endpoint_reachable(&EndpointKind::Stdio(directory.path().join("absent"))).await);
    }

    #[test]
    fn store_id_hashes_an_existing_root_canonically() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("home");
        std::fs::create_dir(&root).unwrap();
        let indirect = root.join("..").join("home");
        assert_eq!(store_id_for(&root), store_id_for(&indirect));
        assert_eq!(store_id_for(&root).len(), 64);
    }
}
