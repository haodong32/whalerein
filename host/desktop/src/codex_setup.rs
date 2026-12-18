//! Local owner guidance for joining a shared Codex App Server.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Instructions {
    pub running: bool,
    pub automatic: bool,
    pub cli_command: String,
    pub desktop_command: Option<String>,
    pub server_command: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Client {
    Cli,
    Desktop,
}

#[cfg(target_os = "macos")]
const DESKTOP_APP: &str = "/Applications/ChatGPT.app";
const DESKTOP_BINARY: &str =
    "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";

fn default_socket(profile: &Path) -> PathBuf {
    profile.join("app-server-control/app-server-control.sock")
}

fn codex_binary() -> PathBuf {
    std::env::var_os("WHALEREIN_CODEX_BINARY")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| {
            Path::new(DESKTOP_BINARY)
                .is_file()
                .then(|| PathBuf::from(DESKTOP_BINARY))
        })
        .or_else(|| {
            ["/opt/homebrew/bin/codex", "/usr/local/bin/codex"]
                .into_iter()
                .map(PathBuf::from)
                .find(|path| path.is_file())
        })
        .unwrap_or_else(|| "codex".into())
}

pub(crate) fn instructions(profile: &Path, socket: &Path) -> Instructions {
    let default_socket = default_socket(profile);
    let desktop = cfg!(target_os = "macos") && Path::new(DESKTOP_BINARY).is_file();
    let binary = codex_binary();
    let executable = format!(
        "env CODEX_HOME={} {}",
        quote(&profile.to_string_lossy()),
        quote(&binary.to_string_lossy())
    );
    let socket = socket.to_string_lossy();
    let cli = format!(
        "{executable} --remote {}",
        quote(&format!("unix://{socket}"))
    );
    let launch_desktop = desktop.then(|| {
        format!(
            "open --env {} --env {} '/Applications/ChatGPT.app'",
            quote(&format!("CODEX_HOME={}", profile.display())),
            quote(&format!("CODEX_APP_SERVER_WS_URL=ws+unix://{socket}:/rpc"))
        )
    });
    let standard = socket.as_ref() == default_socket.to_string_lossy();
    let with_server = |client: String| {
        if standard {
            format!("{executable} app-server daemon start && {client}")
        } else {
            client
        }
    };
    Instructions {
        running: user_codex_is_running(),
        automatic: cfg!(target_os = "macos") && standard,
        cli_command: with_server(cli),
        desktop_command: launch_desktop.map(with_server),
        server_command: (!standard).then(|| {
            format!(
                "{executable} app-server --listen {}",
                quote(&format!("unix://{socket}"))
            )
        }),
    }
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Check interactive Codex clients and the Desktop-owned stdio server. Exclude
/// independently run Unix/TCP App Servers from the restart prompt.
fn user_codex_is_running() -> bool {
    has_codex_client(false)
}

fn has_codex_client(terminal_only: bool) -> bool {
    #[cfg(unix)]
    {
        let Ok(output) = std::process::Command::new("ps")
            .args(["-xww", "-o", "pid=", "-o", "comm="])
            .output()
        else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            let Some((pid, executable)) = line.trim().split_once(char::is_whitespace) else {
                return false;
            };
            let executable = executable.trim_start();
            let is_codex = Path::new(executable)
                .file_name()
                .is_some_and(|name| name == "codex" || name == "codex.exe");
            if !is_codex || pid.parse::<u32>().is_err() {
                return false;
            }
            let Ok(command) = std::process::Command::new("ps")
                .args(["-ww", "-p", pid, "-o", "command="])
                .output()
            else {
                return false;
            };
            let args = String::from_utf8_lossy(&command.stdout);
            command.status.success()
                && (!terminal_only || !args.contains(" app-server"))
                && is_client_command(executable, &args)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = terminal_only;
        false
    }
}

#[cfg(any(unix, test))]
fn is_client_command(executable: &str, command: &str) -> bool {
    let desktop = executable.contains("/ChatGPT.app/Contents/Resources/codex-cli/");
    let command = command.trim();
    if command.is_empty() {
        return false;
    }
    if command.contains(" app-server") {
        return desktop
            && !command.contains(" daemon")
            && !command.contains(" unix://")
            && !command.contains(" ws://");
    }
    !command.contains(" --version") && !command.contains(" --help")
}

/// Reasons a restart must not run. The order matches the historical checks:
/// socket, Desktop installation, then a busy Terminal client.
#[cfg(any(target_os = "macos", test))]
fn restart_preflight(
    client: Client,
    custom_socket: bool,
    desktop_installed: bool,
    cli_running: bool,
) -> Option<&'static str> {
    if custom_socket {
        return Some("Start your custom App Server socket in Terminal first.");
    }
    if matches!(client, Client::Desktop) && !desktop_installed {
        return Some("Codex Desktop is not installed at the standard application path.");
    }
    if matches!(client, Client::Cli) && cli_running {
        return Some("Finish the current task and exit Codex in its terminal, then confirm again.");
    }
    None
}

/// The shell script opened in Terminal for a confirmed CLI restart.
#[cfg(any(target_os = "macos", test))]
fn terminal_command_script(
    binary: &Path,
    profile: &Path,
    socket: &Path,
    command_file: &Path,
) -> String {
    format!(
        "#!/bin/sh\n/bin/rm -f -- {}\nexec env CODEX_HOME={} {} --remote {}",
        quote(&command_file.to_string_lossy()),
        quote(&profile.to_string_lossy()),
        quote(&binary.to_string_lossy()),
        quote(&format!("unix://{}", socket.display())),
    )
}

/// Execute only an owner-confirmed launch, using the native CLI's own
/// idempotent daemon command. Hub's background discovery never calls this.
pub(crate) async fn restart(
    profile: PathBuf,
    socket: PathBuf,
    client: Client,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let cli_running = if matches!(client, Client::Cli) {
            tokio::task::spawn_blocking(|| has_codex_client(true))
                .await
                .map_err(|_| "Could not check running Codex terminals.")?
        } else {
            false
        };
        if let Some(error) = restart_preflight(
            client,
            socket != default_socket(&profile),
            Path::new(DESKTOP_BINARY).is_file(),
            cli_running,
        ) {
            return Err(error.into());
        }
        let binary = codex_binary();
        // Prepare the shared service before asking Desktop to exit.
        run_command(
            tokio::process::Command::new(&binary)
                .args(["app-server", "daemon", "start"])
                .env("CODEX_HOME", &profile),
            "The Codex App Server could not start.",
        )
        .await?;
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::metadata(&socket).is_ok_and(|metadata| metadata.file_type().is_socket()) {
            return Err("Codex did not open the configured App Server socket.".into());
        }
        match client {
            Client::Desktop => {
                tokio::task::spawn_blocking(quit_desktop)
                    .await
                    .map_err(|_| "Could not request a Desktop restart.")??;
                let socket_url = format!(
                    "CODEX_APP_SERVER_WS_URL=ws+unix://{}:/rpc",
                    socket.display()
                );
                let profile_env = format!("CODEX_HOME={}", profile.display());
                run_command(
                    tokio::process::Command::new("/usr/bin/open")
                        .arg("--env")
                        .arg(profile_env)
                        .arg("--env")
                        .arg(socket_url)
                        .arg(DESKTOP_APP),
                    "Could not reopen Codex Desktop.",
                )
                .await
            }
            Client::Cli => open_cli_in_terminal(&binary, &profile, &socket).await,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (profile, socket, client);
        Err("Use the Terminal command to connect Codex on this platform.".into())
    }
}

#[cfg(target_os = "macos")]
async fn run_command(command: &mut tokio::process::Command, failure: &str) -> Result<(), String> {
    use std::{process::Stdio, time::Duration};

    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = tokio::time::timeout(Duration::from_secs(30), command.status())
        .await
        .map_err(|_| format!("{failure} The command timed out."))?
        .map_err(|_| failure.to_string())?;
    if !status.success() {
        return Err(failure.into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn quit_desktop() -> Result<(), String> {
    use objc2_app_kit::NSRunningApplication;
    use objc2_foundation::NSString;
    use std::time::{Duration, Instant};

    objc2::rc::autoreleasepool(|_| {
        let identifier = NSString::from_str("com.openai.codex");
        let applications =
            NSRunningApplication::runningApplicationsWithBundleIdentifier(&identifier);
        let desktop_apps: Vec<_> = (0..applications.count())
            .map(|index| applications.objectAtIndex(index))
            .filter(|application| {
                application
                    .bundleURL()
                    .and_then(|url| url.path())
                    .is_some_and(|path| path.to_string() == DESKTOP_APP)
            })
            .collect();
        for application in &desktop_apps {
            if !application.isTerminated() && !application.terminate() {
                return Err(
                    "Codex Desktop declined the quit request. Finish current work and try again."
                        .into(),
                );
            }
        }
        let deadline = Instant::now() + Duration::from_secs(12);
        while desktop_apps
            .iter()
            .any(|application| !application.isTerminated())
        {
            if Instant::now() >= deadline {
                return Err(
                    "Codex Desktop is still open. Complete its quit prompt and try again.".into(),
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    })
}

#[cfg(target_os = "macos")]
async fn open_cli_in_terminal(binary: &Path, profile: &Path, socket: &Path) -> Result<(), String> {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    let mut file = tempfile::Builder::new()
        .prefix("whalerein-codex-")
        .suffix(".command")
        .tempfile()
        .map_err(|_| "Could not prepare the Codex Terminal launch.")?;
    let script = terminal_command_script(binary, profile, socket, file.path());
    writeln!(file, "{script}").map_err(|_| "Could not write the Codex Terminal launch.")?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(|_| "Could not secure the Codex Terminal launch.")?;
    let (_, path) = file
        .keep()
        .map_err(|_| "Could not save the Codex Terminal launch.")?;
    let result = run_command(
        tokio::process::Command::new("/usr/bin/open")
            .args(["-a", "Terminal"])
            .arg(&path),
        "Could not open Codex CLI in Terminal.",
    )
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_request_only_the_configured_socket() {
        let profile = Path::new("/tmp/codex user's profile");
        let socket = profile.join("app-server-control/app-server-control.sock");
        let default = instructions(profile, &socket);
        assert!(default.cli_command.contains("app-server daemon start &&"));
        assert!(default.cli_command.contains("user'\\''s"));
        assert!(default.server_command.is_none());

        let custom = instructions(profile, Path::new("/tmp/custom app/socket"));
        assert!(custom
            .server_command
            .unwrap()
            .ends_with("--listen 'unix:///tmp/custom app/socket'"));
        assert!(!custom.cli_command.contains("daemon start"));
    }

    #[cfg(unix)]
    #[test]
    fn restart_detection_counts_cli_and_desktop_but_not_shared_daemons() {
        let desktop = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";
        assert!(is_client_command(
            desktop,
            &format!("{desktop} app-server --listen stdio://")
        ));
        assert!(!is_client_command(
            desktop,
            &format!("{desktop} app-server --listen unix:///tmp/shared")
        ));
        assert!(is_client_command(
            "/usr/local/bin/codex",
            "/usr/local/bin/codex resume"
        ));
        assert!(!is_client_command(
            "/usr/local/bin/codex",
            "codex app-server daemon start"
        ));
        assert!(!is_client_command(
            "/usr/local/bin/codex",
            "codex --version"
        ));
    }
}

#[cfg(test)]
mod deeper_tests {
    use super::*;

    #[test]
    fn instructions_use_the_configured_binary_when_it_is_an_absolute_file() {
        let _guard = crate::test_support::env_lock();
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("codex");
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("WHALEREIN_CODEX_BINARY", &binary);
        let profile = Path::new("/tmp/profile");
        let socket = default_socket(profile);
        let rendered = instructions(profile, &socket);
        assert!(rendered
            .cli_command
            .contains(&format!("'{}'", binary.display())));
        assert!(rendered.cli_command.contains("app-server daemon start &&"));
        assert_eq!(rendered.server_command, None);
        assert_eq!(
            rendered.desktop_command.is_some(),
            cfg!(target_os = "macos") && Path::new(DESKTOP_BINARY).is_file()
        );

        // A relative path is never trusted as an executable override.
        std::env::set_var("WHALEREIN_CODEX_BINARY", "codex-relative");
        let fallback = instructions(profile, &socket);
        assert!(!fallback.cli_command.contains("codex-relative"));
        // A missing absolute path is ignored as well.
        std::env::set_var("WHALEREIN_CODEX_BINARY", dir.path().join("absent"));
        let fallback = instructions(profile, &socket);
        assert!(!fallback.cli_command.contains("absent"));
        std::env::remove_var("WHALEREIN_CODEX_BINARY");
    }

    #[test]
    fn instructions_fall_back_to_a_discovered_or_bare_binary() {
        let _guard = crate::test_support::env_lock();
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("WHALEREIN_CODEX_BINARY", dir.path().join("missing-codex"));
        let profile = Path::new("/tmp/profile");
        let rendered = instructions(profile, &default_socket(profile));
        std::env::remove_var("WHALEREIN_CODEX_BINARY");
        assert!(rendered.cli_command.contains("env CODEX_HOME="));
        // The fallback resolves an installed CLI or the bare command name.
        assert!(
            rendered.cli_command.contains("'codex'") || rendered.cli_command.contains("/codex'"),
            "{}",
            rendered.cli_command
        );
    }

    #[test]
    fn client_detection_ignores_servers_versions_and_help() {
        let desktop = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";
        assert!(!is_client_command(desktop, ""));
        assert!(!is_client_command(desktop, "codex app-server daemon start"));
        assert!(!is_client_command(
            desktop,
            "codex app-server --listen ws://127.0.0.1:1"
        ));
        assert!(is_client_command(
            "/usr/local/bin/codex",
            "codex exec \"hello\""
        ));
        assert!(!is_client_command("/usr/local/bin/codex", "codex --help"));
        assert!(!is_client_command(
            "/usr/local/bin/codex",
            "codex --version"
        ));
        // Non-Desktop clients attached to a shared server are not restarted.
        assert!(!is_client_command(
            "/usr/local/bin/codex",
            "codex app-server --listen stdio://"
        ));
    }

    #[test]
    fn running_client_detection_returns_a_boolean_without_panicking() {
        let _ = user_codex_is_running();
        let _ = has_codex_client(true);
    }

    #[test]
    fn restart_preflight_orders_socket_desktop_and_busy_terminal_checks() {
        assert_eq!(
            restart_preflight(Client::Cli, true, true, true),
            Some("Start your custom App Server socket in Terminal first.")
        );
        assert_eq!(
            restart_preflight(Client::Desktop, false, false, false),
            Some("Codex Desktop is not installed at the standard application path.")
        );
        assert_eq!(
            restart_preflight(Client::Cli, false, true, true),
            Some("Finish the current task and exit Codex in its terminal, then confirm again.")
        );
        assert_eq!(restart_preflight(Client::Cli, false, true, false), None);
        // A running terminal client does not block a Desktop restart.
        assert_eq!(restart_preflight(Client::Desktop, false, true, true), None);
    }

    #[test]
    fn terminal_launch_script_quotes_every_path() {
        let script = terminal_command_script(
            Path::new("/bin/codex"),
            Path::new("/tmp/profile's"),
            Path::new("/tmp/socket"),
            Path::new("/tmp/launch.command"),
        );
        assert_eq!(
            script,
            "#!/bin/sh\n/bin/rm -f -- '/tmp/launch.command'\nexec env CODEX_HOME='/tmp/profile'\\''s' '/bin/codex' --remote 'unix:///tmp/socket'"
        );
        assert!(!script.ends_with('\n'));
    }

    #[cfg(unix)]
    mod process_table {
        use super::*;

        struct PathGuard(Option<std::ffi::OsString>);

        impl PathGuard {
            fn set(path: &std::path::Path) -> Self {
                let previous = std::env::var_os("PATH");
                std::env::set_var("PATH", path);
                Self(previous)
            }
        }

        impl Drop for PathGuard {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }

        const DESKTOP: &str = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";

        fn install(name: &str, script: &str) -> (tempfile::TempDir, std::path::PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            std::fs::write(&path, script).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            (dir, path)
        }

        #[test]
        fn process_table_detection_distinguishes_clients_from_shared_servers() {
            let _guard = crate::test_support::env_lock();
            let script = format!(
                r#"#!/bin/sh
case "$*" in
  *-xww*) printf '1 /usr/local/bin/codex\n2 /bin/bash\nnotapid /usr/local/bin/codex\n3 /usr/local/bin/codex\n4 {DESKTOP}\n5 /usr/local/bin/codex\n6 /usr/local/bin/codex.exe\ngarbage\n' ;;
  *"-p 1"*) echo '/usr/local/bin/codex app-server --listen stdio://' ;;
  *"-p 3"*) echo '/usr/local/bin/codex resume' ;;
  *"-p 4"*) echo '{DESKTOP} app-server --listen stdio://' ;;
  *"-p 5"*) printf '' ;;
  *"-p 6"*) echo '/usr/local/bin/codex.exe --help' ;;
  *) exit 1 ;;
esac
"#
            );
            let (dir, _ps) = install("ps", &script);
            let _path = PathGuard::set(dir.path());
            assert!(has_codex_client(false));
            // A Desktop-owned stdio server is a client, while the terminal
            // filter excludes anything that is an App Server.
            assert!(has_codex_client(true));
            assert!(user_codex_is_running());
        }

        #[test]
        fn a_failing_or_missing_process_listing_is_not_client_evidence() {
            let _guard = crate::test_support::env_lock();
            let (failing, _ps) = install("ps", "#!/bin/sh\nexit 2\n");
            let _path = PathGuard::set(failing.path());
            assert!(!has_codex_client(false));

            let empty = tempfile::tempdir().unwrap();
            std::env::set_var("PATH", empty.path());
            assert!(!has_codex_client(false));
        }
    }

    #[cfg(target_os = "macos")]
    mod macos {
        use super::*;

        fn fake_binary(script: &str) -> (tempfile::TempDir, PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let binary = dir.path().join("codex");
            std::fs::write(&binary, script).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            (dir, binary)
        }

        /// Hide the developer machine's running Codex clients from the process
        /// probe so the test deterministically reaches the restart step it is
        /// asserting instead of the busy-terminal preflight.
        struct NoCodexProcessTable {
            _empty: tempfile::TempDir,
            previous: Option<std::ffi::OsString>,
        }

        impl NoCodexProcessTable {
            fn new() -> Self {
                let empty = tempfile::tempdir().unwrap();
                let previous = std::env::var_os("PATH");
                std::env::set_var("PATH", empty.path());
                Self {
                    _empty: empty,
                    previous,
                }
            }
        }

        impl Drop for NoCodexProcessTable {
            fn drop(&mut self) {
                match self.previous.take() {
                    Some(path) => std::env::set_var("PATH", path),
                    None => std::env::remove_var("PATH"),
                }
            }
        }

        #[tokio::test]
        async fn restart_refuses_a_custom_socket_before_running_anything() {
            let profile = tempfile::tempdir().unwrap();
            let error = restart(
                profile.path().to_path_buf(),
                profile.path().join("custom.sock"),
                Client::Cli,
            )
            .await
            .unwrap_err();
            assert_eq!(
                error,
                "Start your custom App Server socket in Terminal first."
            );
        }

        #[tokio::test]
        async fn restart_requires_the_desktop_app_at_the_standard_path() {
            if Path::new(DESKTOP_BINARY).is_file() {
                return;
            }
            let profile = tempfile::tempdir().unwrap();
            let error = restart(
                profile.path().to_path_buf(),
                default_socket(profile.path()),
                Client::Desktop,
            )
            .await
            .unwrap_err();
            assert_eq!(
                error,
                "Codex Desktop is not installed at the standard application path."
            );
        }

        #[test]
        fn restart_reports_a_failed_server_start() {
            let (dir, binary) = fake_binary("#!/bin/sh\nexit 1\n");
            // Hold the environment lock for the whole test: the sibling case
            // sets the same variable, and releasing it around the restart call
            // lets the two tests observe each other's binary.
            let _guard = crate::test_support::env_lock();
            let _processes = NoCodexProcessTable::new();
            std::env::set_var("WHALEREIN_CODEX_BINARY", &binary);
            let profile = tempfile::tempdir().unwrap();
            let error = tauri::async_runtime::block_on(restart(
                profile.path().to_path_buf(),
                default_socket(profile.path()),
                Client::Cli,
            ))
            .unwrap_err();
            std::env::remove_var("WHALEREIN_CODEX_BINARY");
            drop(dir);
            assert_eq!(error, "The Codex App Server could not start.");
        }

        #[test]
        fn restart_reports_a_missing_app_server_socket() {
            let (dir, binary) = fake_binary("#!/bin/sh\nexit 0\n");
            let _guard = crate::test_support::env_lock();
            let _processes = NoCodexProcessTable::new();
            std::env::set_var("WHALEREIN_CODEX_BINARY", &binary);
            let profile = tempfile::tempdir().unwrap();
            let error = tauri::async_runtime::block_on(restart(
                profile.path().to_path_buf(),
                default_socket(profile.path()),
                Client::Cli,
            ))
            .unwrap_err();
            std::env::remove_var("WHALEREIN_CODEX_BINARY");
            drop(dir);
            assert_eq!(
                error,
                "Codex did not open the configured App Server socket."
            );
        }

        #[tokio::test]
        async fn run_command_reports_exit_status_and_failure() {
            let (dir, binary) = fake_binary("#!/bin/sh\nexit 3\n");
            let mut command = tokio::process::Command::new(&binary);
            let error = run_command(&mut command, "The command failed.")
                .await
                .unwrap_err();
            assert_eq!(error, "The command failed.");
            // A successful no-op command is accepted.
            let script = dir.path().join("ok.sh");
            std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let mut command = tokio::process::Command::new(&script);
            run_command(&mut command, "The command failed.")
                .await
                .unwrap();
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn restart_is_unavailable_outside_macos() {
        let dir = tempfile::tempdir().unwrap();
        let error = restart(
            dir.path().to_path_buf(),
            dir.path()
                .join("app-server-control/app-server-control.sock"),
            Client::Cli,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "Use the Terminal command to connect Codex on this platform."
        );
    }
}
