//! Read-only detection of running DSH web servers.
//!
//! A DSH process is only visible to the Hub when its bridge plugin announces
//! itself. Operators often run DSH before the plugin is installed, so discovery
//! also maps running `dsh` web processes to their profile and loopback port.
//! This is a display hint only: process rows are always offline and never
//! authorize or attach anything.
//!
//! On Unix discovery reads the current user’s processes. On Windows no
//! process table is read; discovery there reports only live bridge
//! announcements.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

/// Default DSH web port for the `web` profile.
pub const DEFAULT_WEB_PORT: u16 = 3080;

/// One running DSH web server, as derived from the process table and a
/// loopback listening check. The command line and executable path never leave
/// this module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningDsh {
    pub profile: String,
    pub port: u16,
    pub home: Option<PathBuf>,
}

/// Detect running DSH web servers on this host. Read-only and best effort: an
/// unavailable process table or unreachable port produces no row.
pub fn detect_running() -> Vec<RunningDsh> {
    #[cfg(unix)]
    {
        detect(&system_processes(), &port_listening, &process_home)
    }
    #[cfg(not(unix))]
    {
        // Documented limitation: without a process table probe, Windows
        // discovery falls back to live bridge announcements.
        Vec::new()
    }
}

/// Pure mapping from a process table to running profiles. `listening` is
/// injected so tests never depend on the host's real sockets. When one profile
/// has more than one server, the lowest port wins so the row is deterministic.
pub(crate) fn detect(
    processes: &[(u32, String)],
    listening: &dyn Fn(u16) -> bool,
    home_for_pid: &dyn Fn(u32) -> Option<PathBuf>,
) -> Vec<RunningDsh> {
    let mut found: BTreeMap<(Option<PathBuf>, String), u16> = BTreeMap::new();
    for (pid, command) in processes {
        let Some((profile, port)) = parse_command(command) else {
            continue;
        };
        if port == 0 || !listening(port) {
            continue;
        }
        found
            .entry((home_for_pid(*pid), profile))
            .and_modify(|existing| *existing = (*existing).min(port))
            .or_insert(port);
    }
    found
        .into_iter()
        .map(|((home, profile), port)| RunningDsh {
            profile,
            port,
            home,
        })
        .collect()
}

/// Extract `(profile, web port)` from one command line.
///
/// Recognized shapes include `dsh web`, `dsh --profile NAME --port N`,
/// `dsh --profile NAME web --port N`, `--profile=NAME` and `--port=N`. The
/// executable may be launched through an absolute path or a `node` wrapper.
pub(crate) fn parse_command(command: &str) -> Option<(String, u16)> {
    let tokens: Vec<&str> = command
        .split_whitespace()
        .map(|token| token.trim_matches(|ch| ch == '\'' || ch == '"'))
        .collect();
    let executable = tokens.first()?;
    let start = if is_dsh_executable(executable) {
        0
    } else if matches!(
        executable.rsplit(['/', '\\']).next(),
        Some("node") | Some("node.exe")
    ) && tokens.get(1).is_some_and(|token| is_dsh_executable(token))
    {
        1
    } else {
        return None;
    };

    let mut profile: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut web = false;
    let mut index = start + 1;
    while index < tokens.len() {
        let token = tokens[index];
        match token {
            "web" => web = true,
            "--profile" => {
                let value = tokens.get(index + 1)?;
                if !is_profile(value) {
                    return None;
                }
                profile = Some((*value).to_string());
                index += 1;
            }
            "--port" => {
                port = Some(parse_port(tokens.get(index + 1)?)?);
                index += 1;
            }
            _ => {
                if let Some(value) = token.strip_prefix("--profile=") {
                    if !is_profile(value) {
                        return None;
                    }
                    profile = Some(value.to_string());
                } else if let Some(value) = token.strip_prefix("--port=") {
                    port = Some(parse_port(value)?);
                }
            }
        }
        index += 1;
    }

    let profile = profile.or_else(|| web.then(|| "web".to_string()))?;
    let port = port.or_else(|| web.then_some(DEFAULT_WEB_PORT))?;
    Some((profile, port))
}

fn is_dsh_executable(token: &str) -> bool {
    matches!(
        token.rsplit(['/', '\\']).next(),
        Some("dsh") | Some("dsh.exe")
    )
}

fn is_profile(value: &str) -> bool {
    !value.starts_with('-') && crate::paths::valid_profile_name(value)
}

fn parse_port(value: &str) -> Option<u16> {
    value.parse::<u16>().ok().filter(|port| *port != 0)
}

#[cfg(unix)]
fn system_processes() -> Vec<(u32, String)> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-xww", "-o", "pid=,command="])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_ps(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(unix)]
fn parse_ps(text: &str) -> Vec<(u32, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, command) = line.split_once(char::is_whitespace)?;
            Some((pid.parse().ok()?, command.trim_start().to_string()))
        })
        .collect()
}

/// Finder usually lacks the PATH that launched the profile. Use that same
/// user's running DSH executable when it can be identified.
pub(crate) fn profile_process(
    home: &std::path::Path,
    profile: &str,
) -> Option<(u32, Option<PathBuf>)> {
    #[cfg(unix)]
    for (pid, command) in system_processes() {
        let Some((name, port)) = parse_command(&command) else {
            continue;
        };
        if name != profile || !port_listening(port) {
            continue;
        }
        let process_home = process_home(pid)
            .or_else(|| std::env::var_os("HOME").map(|base| PathBuf::from(base).join(".dsh")));
        if process_home.as_deref() != Some(home) {
            continue;
        }
        let executable = command.split_whitespace().map(PathBuf::from).find(|path| {
            path.is_absolute()
                && path.is_file()
                && path.file_name().is_some_and(|name| name == "dsh")
        });
        return Some((pid, executable));
    }
    #[cfg(not(unix))]
    let _ = (home, profile);
    None
}

#[cfg(target_os = "macos")]
fn process_home(pid: u32) -> Option<PathBuf> {
    let output = std::process::Command::new("ps")
        .args(["eww", "-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let command = std::str::from_utf8(&output.stdout).ok()?;
    let tail = command.trim_end().rsplit_once(" DSH_HOME=")?.1;
    let end = tail.match_indices(' ').find_map(|(offset, _)| {
        let (name, _) = tail[offset + 1..].split_once('=')?;
        (!name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
        .then_some(offset)
    });
    absolute_home(&tail[..end.unwrap_or(tail.len())])
}

#[cfg(target_os = "linux")]
fn process_home(pid: u32) -> Option<PathBuf> {
    let environment = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let value = environment
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(b"DSH_HOME="))?;
    absolute_home(std::str::from_utf8(value).ok()?)
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn process_home(_: u32) -> Option<PathBuf> {
    None
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn absolute_home(value: &str) -> Option<PathBuf> {
    let home = PathBuf::from(value);
    home.is_absolute()
        .then(|| home.canonicalize().ok())
        .flatten()
}

pub(crate) fn bridge_listening(address: &str) -> bool {
    address.parse::<SocketAddr>().is_ok_and(|socket| {
        socket.ip().is_loopback()
            && TcpStream::connect_timeout(&socket, Duration::from_millis(80)).is_ok()
    })
}

fn port_listening(port: u16) -> bool {
    let timeout = Duration::from_millis(80);
    let ipv4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    if TcpStream::connect_timeout(&ipv4, timeout).is_ok() {
        return true;
    }
    let ipv6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&ipv6, timeout).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_dsh_command_shapes() {
        assert_eq!(
            parse_command("node /home/u/.nvm/bin/dsh web"),
            Some(("web".into(), DEFAULT_WEB_PORT))
        );
        assert_eq!(
            parse_command(
                "node /home/u/.nvm/bin/dsh --profile whalerein-debug --port 3099 --no-open"
            ),
            Some(("whalerein-debug".into(), 3099))
        );
        assert_eq!(
            parse_command("/usr/local/bin/dsh --profile=other web --port=3101"),
            Some(("other".into(), 3101))
        );
        assert_eq!(
            parse_command("dsh --profile web --no-open --port 3232"),
            Some(("web".into(), 3232))
        );
        assert_eq!(parse_command("dsh web --port 0"), None);
    }

    #[test]
    fn rejects_non_server_and_unrelated_commands() {
        assert_eq!(parse_command("dsh plugin --profile web add ./bundle"), None);
        assert_eq!(parse_command("dsh --profile web --dump-config"), None);
        assert_eq!(
            parse_command("node /tmp/web-server --profile web --port 3080"),
            None
        );
        assert_eq!(parse_command("/bin/sh -c 'sleep 1'"), None);
        assert_eq!(parse_command("dsh --profile ../escape web"), None);
        assert_eq!(parse_command("/bin/sh -c /bin/dsh web"), None);
    }

    #[test]
    fn detection_keeps_one_row_per_profile_with_a_listening_port() {
        let processes = vec![
            (1, "node /bin/dsh web".to_string()),
            (2, "node /bin/dsh --profile web --port 3232".to_string()),
            (
                3,
                "node /bin/dsh --profile whalerein-debug --port 3099".to_string(),
            ),
            (
                4,
                "node /bin/dsh --profile not-listening --port 3999".to_string(),
            ),
        ];
        let listening = |port: u16| matches!(port, DEFAULT_WEB_PORT | 3099 | 3232);
        assert_eq!(
            detect(&processes, &listening, &|_| None),
            vec![
                RunningDsh {
                    profile: "web".into(),
                    port: DEFAULT_WEB_PORT,
                    home: None,
                },
                RunningDsh {
                    profile: "whalerein-debug".into(),
                    port: 3099,
                    home: None,
                },
            ]
        );
    }

    #[test]
    fn detection_preserves_distinct_homes_with_the_same_profile() {
        let rows = [(1, "dsh web".into()), (2, "dsh web --port 3237".into())];
        let homes = |pid| Some(PathBuf::from(format!("/profiles/{pid}")));
        let found = detect(&rows, &|_| true, &homes);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].home, homes(1));
        assert_eq!(found[1].home, homes(2));
    }

    #[test]
    fn detection_skips_a_process_when_its_port_is_not_listening() {
        let processes = vec![(1, "dsh web".to_string())];
        assert!(detect(&processes, &|_| false, &|_| None).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn ps_output_is_split_into_pid_and_command() {
        let rows = parse_ps("  123 node /bin/dsh web\nbad line\n 456 dsh --profile x\n");
        assert_eq!(
            rows,
            vec![
                (123, "node /bin/dsh web".to_string()),
                (456, "dsh --profile x".to_string()),
            ]
        );
    }
}
