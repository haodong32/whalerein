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

#[cfg(unix)]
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

/// Execute only an owner-confirmed launch, using the native CLI's own
/// idempotent daemon command. Hub's background discovery never calls this.
pub(crate) async fn restart(
    profile: PathBuf,
    socket: PathBuf,
    client: Client,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if socket != default_socket(&profile) {
            return Err("Start your custom App Server socket in Terminal first.".into());
        }
        if matches!(client, Client::Desktop) && !Path::new(DESKTOP_BINARY).is_file() {
            return Err("Codex Desktop is not installed at the standard application path.".into());
        }
        if matches!(client, Client::Cli)
            && tokio::task::spawn_blocking(|| has_codex_client(true))
                .await
                .map_err(|_| "Could not check running Codex terminals.")?
        {
            return Err(
                "Finish the current task and exit Codex in its terminal, then confirm again."
                    .into(),
            );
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
    let command_file = quote(&file.path().to_string_lossy());
    writeln!(
        file,
        "#!/bin/sh\n/bin/rm -f -- {}\nexec env CODEX_HOME={} {} --remote {}",
        command_file,
        quote(&profile.to_string_lossy()),
        quote(&binary.to_string_lossy()),
        quote(&format!("unix://{}", socket.display())),
    )
    .map_err(|_| "Could not write the Codex Terminal launch.")?;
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
