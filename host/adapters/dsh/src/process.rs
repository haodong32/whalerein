//! Read-only detection of running DSH web servers.
//!
//! A DSH process is only visible to the Hub when its bridge plugin announces
//! itself. Operators often run DSH before the plugin is installed, so discovery
//! also maps running `dsh` web processes to their profile and loopback port.
//! This is a display hint only: process rows are always offline and never
//! authorize or attach anything.
//!
//! On Unix the process table comes from `ps -axo pid=,command=`. On Windows no
//! process table is read; discovery there reports only live bridge
//! announcements.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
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
}

/// Detect running DSH web servers on this host. Read-only and best effort: an
/// unavailable process table or unreachable port produces no row.
pub fn detect_running() -> Vec<RunningDsh> {
    #[cfg(unix)]
    {
        detect(&system_processes(), &port_listening)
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
) -> Vec<RunningDsh> {
    let mut found: BTreeMap<String, u16> = BTreeMap::new();
    for (_, command) in processes {
        let Some((profile, port)) = parse_command(command) else {
            continue;
        };
        if port == 0 || !listening(port) {
            continue;
        }
        found
            .entry(profile)
            .and_modify(|existing| *existing = (*existing).min(port))
            .or_insert(port);
    }
    found
        .into_iter()
        .map(|(profile, port)| RunningDsh { profile, port })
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
    let start = tokens.iter().position(|token| is_dsh_executable(token))?;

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
        .args(["-axo", "pid=,command="])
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
            detect(&processes, &listening),
            vec![
                RunningDsh {
                    profile: "web".into(),
                    port: DEFAULT_WEB_PORT,
                },
                RunningDsh {
                    profile: "whalerein-debug".into(),
                    port: 3099,
                },
            ]
        );
    }

    #[test]
    fn detection_skips_a_process_when_its_port_is_not_listening() {
        let processes = vec![(1, "dsh web".to_string())];
        assert!(detect(&processes, &|_| false).is_empty());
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
