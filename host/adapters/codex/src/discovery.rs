//! Read-only discovery of installed Codex builds and configured endpoints.
//!
//! Discovery never installs, upgrades or starts a product. It reports the
//! binary/version it actually found, the managed data root, explicitly
//! configured external endpoints and whether each endpoint is reachable now.

use std::path::{Path, PathBuf};

use crate::identity::sha256_hex;
use crate::CodexAdapterConfig;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EndpointKind {
    /// Managed App Server on a user-private Unix socket.
    ManagedUnix(PathBuf),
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
            Self::ManagedUnix(path) | Self::ExternalUnix(path) => {
                format!("unix:{}", path.display())
            }
            Self::ExternalWs(url) => url.clone(),
            Self::Stdio(binary) => format!("stdio:{}", binary.display()),
        }
    }

    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::ManagedUnix(path) | Self::ExternalUnix(path) => Some(path),
            Self::Stdio(path) => Some(path),
            Self::ExternalWs(_) => None,
        }
    }
}

pub(crate) fn parse_descriptor(descriptor: &str) -> Option<EndpointKind> {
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
    if let Some(root) = &config.data_root {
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

/// Locate the local Codex profile and its existing App Server endpoint.
/// This only describes the endpoint, even when the server is offline.
pub(crate) fn local_endpoint() -> Option<crate::ExternalEndpoint> {
    #[cfg(unix)]
    {
        let root = match std::env::var_os("CODEX_HOME") {
            Some(path) => PathBuf::from(path),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".codex"),
        };
        if !root.is_absolute() || !root.is_dir() {
            return None;
        }
        let socket = std::env::var_os("WHALEREIN_CODEX_SOCKET")
            .or_else(|| std::env::var_os("WHALEREIN_CODEX_DESKTOP_SOCKET"))
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("app-server-control/app-server-control.sock"));
        if !socket.is_absolute() || socket.to_str().is_none() {
            return None;
        }
        Some(crate::ExternalEndpoint {
            label: "Local".into(),
            descriptor: EndpointKind::ExternalUnix(socket).descriptor(),
            data_root: root,
            store_id: None,
            opt_in: true,
            expected_account: None,
        })
    }
    #[cfg(not(unix))]
    None
}

/// Require a native socket restricted to the current user.
#[cfg(unix)]
pub(crate) fn private_unix_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
        && crate::identity::is_user_private(path)
}

#[cfg(not(unix))]
pub(crate) fn private_unix_socket(_path: &Path) -> bool {
    false
}

pub(crate) fn default_data_root() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join("Library/Application Support/WhaleRein Hub/codex");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("WhaleRein Hub").join("codex");
        }
    }
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        return PathBuf::from(xdg).join("whalerein-hub").join("codex");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".local/share/whalerein-hub")
            .join("codex");
    }
    std::env::temp_dir().join("whalerein-hub-codex")
}

/// Explicit shared-store identifier. Never a raw path.
pub(crate) fn store_id_for(codex_home: &Path) -> String {
    let canonical = codex_home
        .canonicalize()
        .unwrap_or_else(|_| codex_home.to_path_buf());
    sha256_hex(&["whalerein/codex/store/v1", &canonical.to_string_lossy()])
}

/// Fast reachability probe. It opens the transport but does not handshake, so
/// it cannot prove identity; `attach` does that.
pub(crate) async fn endpoint_reachable(kind: &EndpointKind) -> bool {
    match kind {
        EndpointKind::ManagedUnix(path) | EndpointKind::ExternalUnix(path) => {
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
        let unix = EndpointKind::ManagedUnix(PathBuf::from("/tmp/managed.sock"));
        assert_eq!(unix.descriptor(), "unix:/tmp/managed.sock");
        assert_eq!(unix.path(), Some(Path::new("/tmp/managed.sock")));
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
        // Only the first line is inspected; a token without a digit is not a
        // release, so a multi-line banner yields no version.
        assert_eq!(parse_version("codex-cli\n0.130.0\n"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("   \n"), None);
        assert_eq!(
            parse_version("codex-cli v0.130.0-beta"),
            Some("v0.130.0-beta".into())
        );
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
    fn detects_a_cli_profile_socket_without_desktop_configuration() {
        let _serial = ENV_LOCK.lock().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let _codex_home = EnvGuard::set("CODEX_HOME", profile.path());
        let _socket = EnvGuard::unset("WHALEREIN_CODEX_SOCKET");
        let _former_socket = EnvGuard::unset("WHALEREIN_CODEX_DESKTOP_SOCKET");

        let endpoint = local_endpoint().unwrap();
        assert_eq!(endpoint.label, "Local");
        assert_eq!(endpoint.data_root, profile.path());
        let default = profile
            .path()
            .join("app-server-control/app-server-control.sock");
        assert_eq!(
            parse_descriptor(&endpoint.descriptor),
            Some(EndpointKind::ExternalUnix(default))
        );

        let legacy = profile.path().join("legacy.sock");
        let shared = profile.path().join("shared.sock");
        let _former_socket = EnvGuard::set("WHALEREIN_CODEX_DESKTOP_SOCKET", &legacy);
        assert_eq!(
            parse_descriptor(&local_endpoint().unwrap().descriptor),
            Some(EndpointKind::ExternalUnix(legacy))
        );
        let _socket = EnvGuard::set("WHALEREIN_CODEX_SOCKET", &shared);
        assert_eq!(
            parse_descriptor(&local_endpoint().unwrap().descriptor),
            Some(EndpointKind::ExternalUnix(shared))
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_root_honors_platform_and_xdg_roots() {
        let _serial = ENV_LOCK.lock().unwrap();
        let directory = tempfile::tempdir().unwrap();
        {
            let _home = EnvGuard::set("HOME", directory.path());
            let _xdg = EnvGuard::unset("XDG_DATA_HOME");
            let root = default_data_root();
            #[cfg(target_os = "macos")]
            assert_eq!(
                root,
                directory
                    .path()
                    .join("Library/Application Support/WhaleRein Hub/codex")
            );
            #[cfg(not(target_os = "macos"))]
            assert_eq!(
                root,
                directory.path().join(".local/share/whalerein-hub/codex")
            );
        }
        {
            let _home = EnvGuard::unset("HOME");
            let _xdg = EnvGuard::set("XDG_DATA_HOME", directory.path());
            assert_eq!(
                default_data_root(),
                directory.path().join("whalerein-hub").join("codex")
            );
        }
        {
            let _home = EnvGuard::set("HOME", directory.path());
            let _xdg = EnvGuard::unset("XDG_DATA_HOME");
            #[cfg(target_os = "macos")]
            assert_eq!(
                default_data_root(),
                directory
                    .path()
                    .join("Library/Application Support/WhaleRein Hub/codex")
            );
            #[cfg(not(target_os = "macos"))]
            assert_eq!(
                default_data_root(),
                directory.path().join(".local/share/whalerein-hub/codex")
            );
        }
        {
            let _home = EnvGuard::unset("HOME");
            let _xdg = EnvGuard::unset("XDG_DATA_HOME");
            assert_eq!(
                default_data_root(),
                std::env::temp_dir().join("whalerein-hub-codex")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn binary_lookup_prefers_config_then_env_then_path_then_common_roots() {
        let _serial = ENV_LOCK.lock().unwrap();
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

    #[tokio::test]
    async fn reachability_covers_each_endpoint_kind() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing.sock");
        assert!(!endpoint_reachable(&EndpointKind::ManagedUnix(missing.clone())).await);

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
