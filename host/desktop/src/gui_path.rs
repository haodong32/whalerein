//! Hydrate `PATH` when the macOS desktop app is launched from a GUI session.
//!
//! Applications started by `launchd` (Finder, Spotlight, Launchpad, or Login
//! Items) inherit only the minimal system `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`).
//! Toolchains such as Homebrew, `nvm`, `fnm`, `volta`, `mise`, and `pnpm` live
//! outside those directories, causing child commands like `dsh`, `node`, `pnpm`,
//! and `codex` to fail with `ENOENT`.
//!
//! Calling [`hydrate`] once at the start of `run()` while the process is still
//! single-threaded merges the user's login-shell `PATH` and common toolchain
//! locations into `PATH` without importing any other shell variables.

#[cfg(not(target_os = "macos"))]
pub(crate) fn hydrate() {}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::HashSet;
    use std::ffi::{OsStr, OsString};
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const PATH_START_MARKER: &[u8] = b"__WHALEREIN_GUI_PATH_START__";
    const PATH_END_MARKER: &[u8] = b"__WHALEREIN_GUI_PATH_END__";
    const SHELL_TIMEOUT: Duration = Duration::from_millis(2000);
    const POLL_INTERVAL: Duration = Duration::from_millis(20);
    const MAX_SHELL_OUTPUT_BYTES: u64 = 64 * 1024;
    const MAX_NVM_ALIAS_DEPTH: usize = 8;

    const SYSTEM_GUI_PATHS: &[&str] = &[
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
        "/System/Cryptexes/App/usr/bin",
        "/Library/Apple/usr/bin",
    ];

    /// Hydrate the process `PATH` once when launched with macOS's minimal GUI `PATH`.
    ///
    /// Must be called from the single-threaded startup path before spawning any
    /// runtime threads. Terminal launches already carry user directories in `PATH`
    /// and return immediately without spawning a shell.
    pub(crate) fn hydrate() {
        let current = std::env::var_os("PATH");
        if !is_minimal_gui_path(current.as_deref()) {
            return;
        }
        let shell_env = std::env::var_os("SHELL").map(PathBuf::from);
        let shell_path = capture_login_shell_path(shell_env.as_deref(), SHELL_TIMEOUT);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let nvm_dir = std::env::var_os("NVM_DIR").map(PathBuf::from);
        let fallbacks = fallback_path_entries(home.as_deref(), nvm_dir.as_deref());
        if let Some(merged) = merge_paths(current.as_deref(), shell_path.as_deref(), &fallbacks) {
            std::env::set_var("PATH", merged);
        }
    }

    fn is_minimal_gui_path(path: Option<&OsStr>) -> bool {
        let Some(path) = path.filter(|value| !value.is_empty()) else {
            return true;
        };
        std::env::split_paths(path)
            .filter(|entry| !entry.as_os_str().is_empty())
            .all(|entry| {
                entry
                    .to_str()
                    .is_some_and(|dir| SYSTEM_GUI_PATHS.contains(&dir))
            })
    }

    fn shell_invocation(shell: Option<&Path>) -> Option<(PathBuf, Vec<String>)> {
        let program = shell
            .filter(|path| path.is_absolute() && path.is_file())
            .map(Path::to_path_buf)
            .or_else(|| {
                let zsh = PathBuf::from("/bin/zsh");
                zsh.is_file().then_some(zsh)
            })?;
        let start = std::str::from_utf8(PATH_START_MARKER).expect("ASCII marker");
        let end = std::str::from_utf8(PATH_END_MARKER).expect("ASCII marker");
        let args = match program.file_name().and_then(OsStr::to_str) {
            Some("fish") => vec![
                "-l".into(),
                "-c".into(),
                format!("printf '%s%s%s' '{start}' (string join ':' $PATH) '{end}'"),
            ],
            Some("zsh" | "bash" | "sh") => vec![
                "-l".into(),
                "-i".into(),
                "-c".into(),
                format!("printf '{start}%s{end}' \"$PATH\""),
            ],
            _ => return None,
        };
        Some((program, args))
    }

    fn capture_login_shell_path(shell: Option<&Path>, timeout: Duration) -> Option<OsString> {
        let (program, args) = shell_invocation(shell)?;
        // Write stdout to an unlinked temp file rather than a pipe so noisy
        // shell init scripts cannot block on a full pipe buffer and background
        // grandchildren cannot keep EOF open after the shell exits or times out.
        let mut output_file = tempfile::tempfile().ok()?;
        let stdout = output_file.try_clone().ok()?;
        let mut child = Command::new(&program)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return None;
                    }
                    break;
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(POLL_INTERVAL);
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }

        output_file.seek(SeekFrom::Start(0)).ok()?;
        let mut buffer = Vec::new();
        output_file
            .take(MAX_SHELL_OUTPUT_BYTES)
            .read_to_end(&mut buffer)
            .ok()?;
        extract_marked_path(&buffer)
    }

    fn extract_marked_path(output: &[u8]) -> Option<OsString> {
        let end = find_subslice_rev(output, PATH_END_MARKER)?;
        let prefix = &output[..end];
        let start = find_subslice_rev(prefix, PATH_START_MARKER)? + PATH_START_MARKER.len();
        let value = &prefix[start..];
        (!value.is_empty()).then(|| OsString::from_vec(value.to_vec()))
    }

    fn find_subslice_rev(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() || needle.len() > haystack.len() {
            return None;
        }
        haystack
            .windows(needle.len())
            .rposition(|window| window == needle)
    }

    fn fallback_path_entries(home: Option<&Path>, nvm_dir: Option<&Path>) -> Vec<PathBuf> {
        let mut candidates = vec![
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/opt/homebrew/sbin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/local/sbin"),
        ];
        if let Some(home) = home {
            for relative in [
                ".local/bin",
                ".npm-global/bin",
                "Library/pnpm",
                ".volta/bin",
                "Library/Application Support/fnm/aliases/default/bin",
                ".local/share/fnm/aliases/default/bin",
                ".fnm/current/bin",
                ".local/share/mise/shims",
                ".asdf/shims",
                ".cargo/bin",
            ] {
                candidates.push(home.join(relative));
            }
        }
        let nvm_root = nvm_dir
            .filter(|path| !path.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| home.map(|home| home.join(".nvm")));
        if let Some(nvm_bin) = nvm_root.as_deref().and_then(resolve_nvm_bin) {
            candidates.push(nvm_bin);
        }
        candidates.retain(|dir| dir.is_dir());
        candidates
    }

    fn resolve_nvm_bin(nvm_dir: &Path) -> Option<PathBuf> {
        let versions_dir = nvm_dir.join("versions").join("node");
        let mut versions: Vec<((u64, u64, u64), String, PathBuf)> =
            std::fs::read_dir(&versions_dir)
                .ok()?
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let bin = entry.path().join("bin");
                    if !bin.is_dir() {
                        return None;
                    }
                    let parsed = parse_semver_triple(&name)?;
                    Some((parsed, name, bin))
                })
                .collect();
        if versions.is_empty() {
            return None;
        }
        versions.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));

        if let Some(alias) = resolve_nvm_alias(nvm_dir, "default", &versions) {
            return Some(alias);
        }
        versions.into_iter().next().map(|(_, _, bin)| bin)
    }

    fn resolve_nvm_alias(
        nvm_dir: &Path,
        initial: &str,
        versions: &[((u64, u64, u64), String, PathBuf)],
    ) -> Option<PathBuf> {
        let mut current = initial.to_string();
        for _ in 0..MAX_NVM_ALIAS_DEPTH {
            let alias_file = nvm_dir.join("alias").join(&current);
            let target = std::fs::read_to_string(alias_file).ok()?;
            let target = target.trim();
            if target.is_empty() {
                return None;
            }
            if let Some(bin) = match_nvm_version(target, versions) {
                return Some(bin);
            }
            if target == current || target.contains("..") || Path::new(target).is_absolute() {
                return None;
            }
            current = target.to_string();
        }
        None
    }

    fn match_nvm_version(
        selector: &str,
        versions: &[((u64, u64, u64), String, PathBuf)],
    ) -> Option<PathBuf> {
        let normalized = selector.strip_prefix('v').unwrap_or(selector);
        if normalized.is_empty()
            || !normalized
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        {
            return None;
        }
        let exact = format!("v{normalized}");
        let prefix = format!("v{normalized}.");
        versions
            .iter()
            .find(|(_, name, _)| name == &exact || name.starts_with(&prefix))
            .map(|(_, _, bin)| bin.clone())
    }

    fn parse_semver_triple(name: &str) -> Option<(u64, u64, u64)> {
        let trimmed = name.strip_prefix('v').unwrap_or(name);
        let mut parts = trimmed.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        let patch = parts
            .next()
            .and_then(|part| part.split('-').next())
            .and_then(|part| part.parse().ok())
            .unwrap_or(0);
        Some((major, minor, patch))
    }

    fn merge_paths(
        current: Option<&OsStr>,
        shell: Option<&OsStr>,
        fallbacks: &[PathBuf],
    ) -> Option<OsString> {
        let mut seen = HashSet::new();
        let mut merged = Vec::new();
        // `hydrate()` only runs for minimal macOS system PATHs (`/usr/bin:...`),
        // so user shell entries and toolchain fallbacks must precede inherited
        // system directories instead of letting `/usr/bin` shadow them.
        if let Some(shell) = shell {
            for entry in std::env::split_paths(shell) {
                if !entry.as_os_str().is_empty() && seen.insert(entry.clone()) {
                    merged.push(entry);
                }
            }
        }
        for entry in fallbacks {
            if !entry.as_os_str().is_empty() && seen.insert(entry.clone()) {
                merged.push(entry.clone());
            }
        }
        if let Some(current) = current {
            for entry in std::env::split_paths(current) {
                if !entry.as_os_str().is_empty() && seen.insert(entry.clone()) {
                    merged.push(entry);
                }
            }
        }
        (!merged.is_empty())
            .then(|| std::env::join_paths(merged).ok())
            .flatten()
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::PermissionsExt;

        use super::*;
        use crate::test_support::env_lock;

        fn write_executable(path: &Path, body: &str) {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        struct EnvRestore {
            key: &'static str,
            previous: Option<OsString>,
        }

        impl EnvRestore {
            fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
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

        impl Drop for EnvRestore {
            fn drop(&mut self) {
                match self.previous.take() {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }

        #[test]
        fn identifies_minimal_macos_gui_paths() {
            assert!(is_minimal_gui_path(None));
            assert!(is_minimal_gui_path(Some(OsStr::new(""))));
            assert!(is_minimal_gui_path(Some(OsStr::new(
                "/usr/bin:/bin:/usr/sbin:/sbin"
            ))));
            assert!(is_minimal_gui_path(Some(OsStr::new(
                "/System/Cryptexes/App/usr/bin:/usr/bin:/bin:/usr/sbin:/sbin:/Library/Apple/usr/bin"
            ))));
            assert!(!is_minimal_gui_path(Some(OsStr::new(
                "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
            ))));
            assert!(!is_minimal_gui_path(Some(OsStr::new(
                "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
            ))));
        }

        #[test]
        fn extracts_last_marked_path_ignoring_shell_noise() {
            let output = format!(
                "Welcome to zsh\n{}first{}\nnoise\n{}/opt/homebrew/bin:/usr/bin{}\ntrailing\n",
                std::str::from_utf8(PATH_START_MARKER).unwrap(),
                std::str::from_utf8(PATH_END_MARKER).unwrap(),
                std::str::from_utf8(PATH_START_MARKER).unwrap(),
                std::str::from_utf8(PATH_END_MARKER).unwrap(),
            );
            assert_eq!(
                extract_marked_path(output.as_bytes()),
                Some(OsString::from("/opt/homebrew/bin:/usr/bin"))
            );
            assert_eq!(extract_marked_path(b"no markers"), None);
            let empty = format!(
                "{}{}",
                std::str::from_utf8(PATH_START_MARKER).unwrap(),
                std::str::from_utf8(PATH_END_MARKER).unwrap(),
            );
            assert_eq!(extract_marked_path(empty.as_bytes()), None);
            assert_eq!(find_subslice_rev(b"abc", b""), None);
            assert_eq!(find_subslice_rev(b"ab", b"abcd"), None);
        }

        #[test]
        fn shell_invocation_handles_posix_fish_and_unsupported_shells() {
            let dir = tempfile::tempdir().unwrap();
            let zsh = dir.path().join("zsh");
            let fish = dir.path().join("fish");
            let custom = dir.path().join("nu");
            for path in [&zsh, &fish, &custom] {
                write_executable(path, "#!/bin/sh\nexit 0\n");
            }
            let (program, args) = shell_invocation(Some(&zsh)).unwrap();
            assert_eq!(program, zsh);
            assert_eq!(&args[..3], &["-l", "-i", "-c"]);

            let (program, args) = shell_invocation(Some(&fish)).unwrap();
            assert_eq!(program, fish);
            assert_eq!(&args[..2], &["-l", "-c"]);
            assert!(args[2].contains("string join ':' $PATH"));

            assert!(shell_invocation(Some(&custom)).is_none());
            assert_eq!(shell_invocation(None).unwrap().0, PathBuf::from("/bin/zsh"));
        }

        #[test]
        fn captures_shell_path_and_bounds_timeouts_and_failures() {
            let dir = tempfile::tempdir().unwrap();

            let good = dir.path().join("zsh");
            write_executable(
                &good,
                &format!(
                    "#!/bin/sh\necho 'noisy banner'\nprintf '{}/custom/bin:/usr/bin{}'\n",
                    std::str::from_utf8(PATH_START_MARKER).unwrap(),
                    std::str::from_utf8(PATH_END_MARKER).unwrap(),
                ),
            );
            assert_eq!(
                capture_login_shell_path(Some(&good), Duration::from_secs(2)),
                Some(OsString::from("/custom/bin:/usr/bin"))
            );

            let failing = dir.path().join("bash");
            write_executable(&failing, "#!/bin/sh\nexit 1\n");
            assert_eq!(
                capture_login_shell_path(Some(&failing), Duration::from_secs(2)),
                None
            );

            let slow = dir.path().join("sh");
            write_executable(&slow, "#!/bin/sh\nsleep 5\n");
            let started = Instant::now();
            assert_eq!(
                capture_login_shell_path(Some(&slow), Duration::from_millis(80)),
                None
            );
            assert!(started.elapsed() < Duration::from_secs(2));
        }

        #[test]
        fn resolves_nvm_default_alias_chain_and_falls_back_to_highest_version() {
            let dir = tempfile::tempdir().unwrap();
            let nvm = dir.path().join(".nvm");
            let v20 = nvm.join("versions/node/v20.11.0/bin");
            let v22 = nvm.join("versions/node/v22.14.0/bin");
            let v22_old = nvm.join("versions/node/v22.2.0/bin");
            for path in [&v20, &v22, &v22_old] {
                std::fs::create_dir_all(path).unwrap();
            }
            // Without an alias file, pick the highest installed semver.
            assert_eq!(resolve_nvm_bin(&nvm), Some(v22.clone()));

            // Follow default -> lts/iron -> 20 -> v20.11.0/bin.
            let lts_dir = nvm.join("alias/lts");
            std::fs::create_dir_all(&lts_dir).unwrap();
            std::fs::write(nvm.join("alias/default"), "lts/iron\n").unwrap();
            std::fs::write(lts_dir.join("iron"), "20\n").unwrap();
            assert_eq!(resolve_nvm_bin(&nvm), Some(v20.clone()));

            // Prefix "22" resolves to the highest 22.x version.
            std::fs::write(nvm.join("alias/default"), "22\n").unwrap();
            assert_eq!(resolve_nvm_bin(&nvm), Some(v22.clone()));

            // Cyclic, absolute, or empty aliases fall back cleanly to the highest version.
            std::fs::write(nvm.join("alias/default"), "default\n").unwrap();
            assert_eq!(resolve_nvm_bin(&nvm), Some(v22.clone()));
            std::fs::write(nvm.join("alias/default"), "/etc/passwd\n").unwrap();
            assert_eq!(resolve_nvm_bin(&nvm), Some(v22.clone()));
            std::fs::write(nvm.join("alias/default"), "\n").unwrap();
            assert_eq!(resolve_nvm_bin(&nvm), Some(v22.clone()));
        }

        #[test]
        fn merges_paths_in_priority_order_without_duplicates() {
            let merged = merge_paths(
                Some(OsStr::new("/usr/bin:/bin:/sbin")),
                Some(OsStr::new("/custom/nvm/bin:/opt/homebrew/bin:/usr/bin")),
                &[
                    PathBuf::from("/opt/homebrew/bin"),
                    PathBuf::from("/fallback/pnpm"),
                ],
            )
            .unwrap();
            let parts: Vec<PathBuf> = std::env::split_paths(&merged).collect();
            assert_eq!(
                parts,
                vec![
                    PathBuf::from("/custom/nvm/bin"),
                    PathBuf::from("/opt/homebrew/bin"),
                    PathBuf::from("/usr/bin"),
                    PathBuf::from("/fallback/pnpm"),
                    PathBuf::from("/bin"),
                    PathBuf::from("/sbin"),
                ]
            );
            // When shell capture fails, fallbacks still precede minimal system dirs.
            let fallback_only = merge_paths(
                Some(OsStr::new("/usr/bin:/bin")),
                None,
                &[PathBuf::from("/opt/homebrew/bin")],
            )
            .unwrap();
            let fallback_parts: Vec<PathBuf> = std::env::split_paths(&fallback_only).collect();
            assert_eq!(
                fallback_parts,
                vec![
                    PathBuf::from("/opt/homebrew/bin"),
                    PathBuf::from("/usr/bin"),
                    PathBuf::from("/bin"),
                ]
            );
            assert_eq!(merge_paths(None, None, &[]), None);
        }

        #[test]
        fn hydrate_populates_minimal_gui_path_and_skips_terminal_path() {
            let _lock = env_lock();
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let pnpm_dir = home.join("Library/pnpm");
            let nvm_bin = home.join(".nvm/versions/node/v22.14.0/bin");
            let shell_bin = dir.path().join("shell-bin");
            for path in [&pnpm_dir, &nvm_bin, &shell_bin] {
                std::fs::create_dir_all(path).unwrap();
            }
            let fake_shell = dir.path().join("zsh");
            write_executable(
                &fake_shell,
                &format!(
                    "#!/bin/sh\nprintf '{}{}:/usr/bin{}'\n",
                    std::str::from_utf8(PATH_START_MARKER).unwrap(),
                    shell_bin.display(),
                    std::str::from_utf8(PATH_END_MARKER).unwrap(),
                ),
            );

            {
                let _path = EnvRestore::set("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
                let _shell = EnvRestore::set("SHELL", &fake_shell);
                let _home = EnvRestore::set("HOME", &home);
                let _nvm = EnvRestore::unset("NVM_DIR");

                hydrate();

                let hydrated: Vec<PathBuf> =
                    std::env::split_paths(&std::env::var_os("PATH").unwrap()).collect();
                assert_eq!(hydrated[0], shell_bin);
                assert!(hydrated.contains(&PathBuf::from("/usr/bin")));
                assert!(hydrated.contains(&pnpm_dir));
                assert!(hydrated.contains(&nvm_bin));
            }

            // A non-minimal terminal PATH is left completely untouched.
            let terminal_bin = dir.path().join("terminal-only");
            let terminal_path = format!("{}:/usr/bin:/bin", terminal_bin.display());
            {
                let _path = EnvRestore::set("PATH", &terminal_path);
                let _shell = EnvRestore::set("SHELL", &fake_shell);
                let _home = EnvRestore::set("HOME", &home);

                hydrate();

                assert_eq!(
                    std::env::var_os("PATH"),
                    Some(OsString::from(&terminal_path))
                );
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use macos::hydrate;
