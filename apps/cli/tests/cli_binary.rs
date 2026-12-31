//! Verify the executable's public startup and command contracts.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::time::{Duration, Instant};

use serde_json::Value;
use whalerein_core::api::test_support::wire as whalerein_proto;
use whalerein_core::api::test_support::FakeAccess;

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_whalerein"))
}

fn selected(dir: &Path, service: &str) -> PathBuf {
    let config = dir.join("selected.toml");
    std::fs::write(
        &config,
        format!("version = 1\nservice = \"{service}\"\ndata_dir = \"instance\"\n"),
    )
    .unwrap();
    config
}

fn bare_invocation(config: &Path) -> Command {
    let mut command = binary();
    command.arg("--config").arg(config).arg("--json");
    command
}

fn invocation(config: &Path) -> Command {
    #[allow(unused_mut)] // Only the Unix path appends the isolated secrets directory.
    let mut command = bare_invocation(config);
    #[cfg(unix)]
    if let Some(dir) = config.parent() {
        command.arg("--secrets-dir").arg(dir.join("test-secrets"));
    }
    command
}

fn human_invocation(config: &Path) -> Command {
    let mut command = binary();
    command.arg("--config").arg(config);
    #[cfg(unix)]
    if let Some(dir) = config.parent() {
        command.arg("--secrets-dir").arg(dir.join("test-secrets"));
    }
    command
}

fn outcome(result: &Output, code: i32) -> Value {
    assert_eq!(result.status.code(), Some(code), "{result:?}");
    let stdout = std::str::from_utf8(&result.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{result:?}");
    let value: Value = serde_json::from_str(stdout).unwrap();
    assert_eq!(value["schema"], "whalerein/client/v1");
    value
}

#[test]
fn verbose_diagnostics_preserve_json_output_and_stay_on_stderr() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let quiet = invocation(&config).arg("status").output().unwrap();
    let expected = outcome(&quiet, 0);
    assert!(quiet.stderr.is_empty());

    for args in [["--verbose", "status"], ["status", "-v"]] {
        let result = invocation(&config).args(args).output().unwrap();
        assert_eq!(outcome(&result, 0), expected);
        let stderr = String::from_utf8(result.stderr).unwrap();
        assert!(!stderr.contains("selected.toml"));
        let events: Vec<Value> = stderr
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events[0]["event"], "command_started");
        assert_eq!(events[0]["configuration_source"], "explicit");
        assert_eq!(events[1]["event"], "configuration_loaded");
        assert_eq!(events[1]["level"], "info");
        let trace_id = events[1]["trace_id"].as_str().unwrap();
        assert_eq!(trace_id.len(), 32);
        assert!(events.iter().all(|event| event["trace_id"] == trace_id));
        assert_eq!(events[2]["event"], "command_completed");
        assert_eq!(events[2]["exit_code"], 0);
        assert_eq!(events[2]["outcome_exit_code"], 0);
    }
}

#[test]
fn verbose_diagnostics_cover_configuration_failure_and_text_output() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("private-fixture-name.toml");
    let result = invocation(&missing)
        .args(["--verbose", "status"])
        .output()
        .unwrap();
    let value = outcome(&result, 2);
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(!stderr.contains("private-fixture-name"));
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[1]["event"], "configuration_failed");
    assert_eq!(events[1]["code"], value["error"]["code"]);
    assert_eq!(events[2]["exit_code"], 2);
    let trace_id = events[1]["trace_id"].as_str().unwrap();
    assert!(events.iter().all(|event| event["trace_id"] == trace_id));

    let config = selected(temp.path(), "standalone");
    let result = binary()
        .arg("--config")
        .arg(config)
        .args(["status", "--verbose"])
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(String::from_utf8(result.stderr)
        .unwrap()
        .contains("INFO configuration_loaded"));
    assert!(!String::from_utf8(result.stdout)
        .unwrap()
        .contains("configuration_loaded"));
}

#[test]
fn verbose_diagnostics_correlate_missing_home_before_core_opens() {
    let result = binary()
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .args(["--verbose", "--json", "status"])
        .output()
        .unwrap();
    let value = outcome(&result, 2);
    let stderr = String::from_utf8(result.stderr).unwrap();
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events[0]["event"], "command_started");
    assert_eq!(events[1]["event"], "configuration_failed");
    assert_eq!(events[1]["code"], value["error"]["code"]);
    assert_eq!(events[2]["event"], "command_completed");
    let trace_id = events[0]["trace_id"].as_str().unwrap();
    assert!(events.iter().all(|event| event["trace_id"] == trace_id));
}

#[cfg(unix)]
#[test]
fn verbose_diagnostics_report_the_process_exit_after_a_closed_stdout() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let temp = tempfile::tempdir().unwrap();
    let (reader, writer) = UnixStream::pair().unwrap();
    drop(reader);
    let result = invocation(&temp.path().join("missing.toml"))
        .args(["--verbose", "status"])
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(0));
    let stderr = String::from_utf8(result.stderr).unwrap();
    let completion: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(completion["event"], "command_completed");
    assert_eq!(completion["exit_code"], 0);
    assert_eq!(completion["outcome_exit_code"], 2);
}

#[cfg(unix)]
#[test]
fn verbose_diagnostics_exit_even_with_a_blocked_stderr() {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let (reader, mut writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    for bytes in [&[0; 4096][..], &[0][..]] {
        loop {
            match writer.write(bytes) {
                Ok(count) => assert_ne!(count, 0),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("could not fill stderr fixture: {error}"),
            }
        }
    }
    writer.set_nonblocking(false).unwrap();

    let mut child = invocation(&config)
        .args(["--verbose", "status"])
        .stdout(Stdio::piped())
        .stderr(Stdio::from(OwnedFd::from(writer)))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("command did not exit with stderr blocked");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let result = child.wait_with_output().unwrap();
    drop(reader);
    assert_eq!(outcome(&result, 0)["command"], "status");
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_connect_after_pairing_commit_reports_the_pairing() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let access = FakeAccess::start().await;
    access.ws.set_admitting(false);
    let host = access.host.lock().unwrap().host_id.clone();
    let invitation = access.pairing_uri();

    let mut child = invocation(&config)
        .args(["host", "connect", "--invite-stdin", "--yes"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(invitation.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
    }

    // Pairing commits before the bounded WebSocket-readiness wait. Wait for
    // the persisted default Host so the signal is delivered after the pairing
    // is durable, while the command is still waiting for the Host connection.
    let default_host = temp.path().join("instance/state/default-host.json");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if default_host.is_file()
            && std::fs::read_to_string(&default_host).is_ok_and(|recorded| recorded.contains(&host))
        {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("connect exited before pairing committed: {status}");
        }
        assert!(Instant::now() < deadline, "pairing did not commit in time");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "connect should still be waiting for the Host WebSocket"
    );
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );

    let output = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    let value = outcome(&output, 7);
    assert_eq!(value["command"], "host.connect");
    assert_eq!(value["error"]["code"], "timeout");
    assert_eq!(value["data"]["host_id"], host);
    assert_eq!(value["data"]["paired"], true);
    assert_eq!(value["data"]["ws_ready"], false);
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("paired"), "{message}");
    assert!(message.contains("interrupted"), "{message}");
    assert!(message.contains("host connect"), "{message}");
    assert!(!message.contains("Nothing was sent"), "{message}");
}

/// Pair one Standalone profile, drop its chosen default Host so a session
/// selector has to fall back to the Host directory, and make that directory
/// read wait before answering. `hosts_queries` is reset so a caller can observe
/// when the CLI actually reached the delayed network read.
#[cfg(unix)]
fn paired_with_slow_host_directory(
    delay: Duration,
) -> (
    tokio::runtime::Runtime,
    tempfile::TempDir,
    PathBuf,
    whalerein_core::api::test_support::FakeAccess,
) {
    use whalerein_core::api::test_support::FakeAccess;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let mut pairing = invocation(&config)
        .args(["--yes", "host", "connect", "--invite-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pairing
        .stdin
        .take()
        .unwrap()
        .write_all(access.pairing_uri().as_bytes())
        .unwrap();
    let paired = pairing.wait_with_output().unwrap();
    assert_eq!(paired.status.code(), Some(0), "{paired:?}");

    // The profile keeps its Host authorization; only the chosen default is
    // absent, so resolution must list the Host directory to select the Host.
    std::fs::remove_file(temp.path().join("instance/state/default-host.json")).unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.hosts_delay_ms = delay.as_millis() as u64;
        host.hosts_queries = 0;
        host.sessions = vec![whalerein_proto::SessionSummary {
            session_id: "session-alpha".into(),
            title: "Alpha".into(),
            cwd: "/work".into(),
            updated_at_unix_ms: 1,
            agent_available: true,
            instance_id: "test-agent".into(),
            ..Default::default()
        }];
    }
    (runtime, temp, config, access)
}

/// Deliver SIGINT once a pre-dispatch resolution read is in flight and require
/// prompt, documented pre-submission cancellation. A signal that only reaches
/// the dispatch select after the network read returns is observed here as a
/// long buffered delay.
#[cfg(unix)]
fn assert_sigint_cancels_slow_resolution(
    config: &Path,
    access: &whalerein_core::api::test_support::FakeAccess,
    args: &[&str],
    expected_command: &str,
) {
    let mut child = invocation(config)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until the command reached the delayed Host-directory read. This is
    // the point where resolution is waiting on the network.
    let reached = Instant::now() + Duration::from_secs(10);
    loop {
        if access.host.lock().unwrap().hosts_queries > 0 {
            break;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let output = child.wait_with_output().unwrap();
            panic!(
                "command exited before resolution reached the Host directory: {status}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(
            Instant::now() < reached,
            "resolution never reached the Host directory read"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let signaled = Instant::now();
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let deadline = signaled + Duration::from_secs(12);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "SIGINT during a slow resolution did not stop the command within 12s: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let elapsed = signaled.elapsed();
    let output = child.wait_with_output().unwrap();
    let value = outcome(&output, 2);
    assert_eq!(value["command"], expected_command);
    assert_eq!(value["error"]["code"], "cancelled");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("Nothing was sent to the Host"),
        "{message}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "SIGINT was buffered for {elapsed:?} while resolution waited on the Host directory; \
         a signal before submission must cancel promptly: {value}"
    );
}

#[cfg(unix)]
#[test]
fn sigint_during_slow_session_resolution_cancels_promptly() {
    let (_runtime, _temp, config, access) = paired_with_slow_host_directory(Duration::from_secs(8));
    assert_sigint_cancels_slow_resolution(
        &config,
        &access,
        &["session", "show", "SESSION-ALP"],
        "session.show",
    );
}

#[cfg(unix)]
#[test]
fn sigint_during_slow_app_open_resolution_cancels_promptly() {
    let (_runtime, _temp, config, access) = paired_with_slow_host_directory(Duration::from_secs(8));
    assert_sigint_cancels_slow_resolution(
        &config,
        &access,
        &["app", "open", "SESSION-ALP"],
        "app.open",
    );
}

#[test]
fn fresh_cloud_status_only_reads_selected_file() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "whalerein_cloud");
    let other = tempfile::tempdir().unwrap();
    let result = invocation(&config)
        .env("WHALEREIN_CONFIG", "/nonexistent.toml")
        .env("WHALEREIN_DATA_DIR", other.path())
        .env("WHALEREIN_ENVIRONMENT", "staging")
        .current_dir(other.path())
        .arg("status")
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["command"], "status");
    assert_eq!(value["data"]["service"], "whalerein_cloud");
    assert_eq!(value["data"]["account_state"], "signed_out");
    assert_eq!(value["data"]["device_access"], "sign_in_required");
    assert_eq!(value["data"]["remote_signout_pending"], false);
    assert!(value["data"]["testing_environment"].is_null());
    assert!(value["data"]["instance_id"].is_null());
    assert_eq!(
        Path::new(value["data"]["data_dir"].as_str().unwrap()),
        temp.path().canonicalize().unwrap().join("instance")
    );
    assert!(!temp.path().join("instance").exists());
    assert_eq!(std::fs::read_dir(other.path()).unwrap().count(), 0);
}

#[test]
fn a_cloud_host_list_never_falls_back_to_a_standalone_directory() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "whalerein_cloud");
    let result = invocation(&config)
        .arg("host")
        .arg("list")
        .output()
        .unwrap();
    let value = outcome(&result, 4);
    assert_eq!(value["command"], "host.list");
    assert_eq!(value["error"]["code"], "unauthorized");
    assert!(
        value["data"].is_null(),
        "no Standalone host list is fabricated"
    );
    assert!(!temp.path().join("instance").exists());
}

#[test]
fn default_path_uses_the_platform_home() {
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".whalerein");
    std::fs::create_dir(&directory).unwrap();
    let config = selected(&directory, "standalone");
    std::fs::rename(config, directory.join("config.toml")).unwrap();
    let result = binary()
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .args(["--json", "status"])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["data"]["account_state"], "not_applicable");
    assert!(!directory.join("instance").exists());
}

#[test]
fn selecting_a_missing_file_never_falls_back_or_initializes() {
    let temp = tempfile::tempdir().unwrap();
    let other = selected(temp.path(), "standalone");
    let missing = temp.path().join("missing.toml");
    let result = invocation(&missing)
        .env("WHALEREIN_CONFIG", other)
        .arg("status")
        .output()
        .unwrap();
    let value = outcome(&result, 2);
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("missing.toml"));
    assert!(!missing.exists());
    assert!(!temp.path().join("instance").exists());
}

#[test]
fn rejects_unknown_config_and_preserves_a_legacy_directory() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let dir = temp.path().join("instance");
    std::fs::create_dir(&dir).unwrap();
    let old_file = dir.join("config.json");
    std::fs::write(&old_file, b"legacy fixture").unwrap();
    let value = outcome(&invocation(&config).arg("status").output().unwrap(), 2);
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("fresh data_dir"));
    assert_eq!(std::fs::read(&old_file).unwrap(), b"legacy fixture");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

    std::fs::write(
        &config,
        "version=1\nservice='standalone'\ndata_dir='new'\nendpoint='https://example.test'\n",
    )
    .unwrap();
    outcome(&invocation(&config).arg("status").output().unwrap(), 2);
    assert!(!temp.path().join("new").exists());
}

#[test]
fn help_discovers_the_full_journey_and_leaf_host_placement() {
    let help = binary().arg("--help").output().unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for fragment in [
        "--verbose",
        "login",
        "host list",
        "host connect",
        "session list",
        "session send",
        "--invite-stdin",
    ] {
        assert!(help.contains(fragment), "{fragment}: {help}");
    }
    let help = binary()
        .args(["--json", "session", "send", "--help"])
        .output()
        .unwrap();
    let value = outcome(&help, 0);
    let text = value["data"]["help"].as_str().unwrap();
    assert!(text.contains("--host"));
    assert!(text.contains("--detach"));
}

#[test]
fn removed_surfaces_are_usage_errors() {
    for args in [
        vec!["config", "show"],
        vec!["profile", "current"],
        vec!["account-status"],
        vec!["pair", "-"],
        vec!["hosts"],
        vec!["send", "s", "text"],
        vec!["--environment", "local", "status"],
        vec!["--data-dir", "legacy", "status"],
        vec!["--host", "h", "session", "list"],
        vec!["session", "--host", "h", "list"],
    ] {
        let result = binary().arg("--json").args(&args).output().unwrap();
        let value = outcome(&result, 2);
        assert_eq!(value["error"]["code"], "invalid_argument", "{args:?}");
    }
}

#[test]
fn repeated_host_scope_is_a_usage_error() {
    let result = binary()
        .args([
            "--json", "session", "list", "--host", "host-a", "--host", "host-b",
        ])
        .output()
        .unwrap();
    assert_eq!(outcome(&result, 2)["error"]["code"], "invalid_argument");
}

#[test]
fn zero_watch_or_wait_timeout_is_a_usage_error() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    for action in ["watch", "wait"] {
        let result = invocation(&config)
            .args(["session", action, "session-1", "--timeout", "0"])
            .output()
            .unwrap();
        assert_eq!(outcome(&result, 2)["error"]["code"], "invalid_argument");
    }
}

#[test]
fn unpaired_host_listing_names_the_next_command() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let result = human_invocation(&config)
        .args(["host", "list"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(4));
    let text = String::from_utf8(result.stderr).unwrap();
    assert!(text.contains("not_paired"));
    assert!(text.contains("whalerein host connect --invite-stdin"));
}

#[test]
fn a_named_profile_can_be_selected_without_signing_in_again() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join(".whalerein/profiles/work");
    std::fs::create_dir_all(&profile).unwrap();
    let path = profile.join("config.toml");
    std::fs::write(
        &path,
        "version=1\nservice='whalerein_cloud'\ndata_dir='./state'\n",
    )
    .unwrap();

    let command = || {
        let mut command = binary();
        command
            .env("HOME", temp.path())
            .env("USERPROFILE", temp.path());
        command.arg("--json");
        command
    };
    let before = command().arg("status").output().unwrap();
    assert_eq!(outcome(&before, 0)["data"]["account_state"], "signed_out");
    let switched = command().args(["profile", "use", "work"]).output().unwrap();
    assert_eq!(outcome(&switched, 0)["data"]["profile"], "work");
    let after = command().arg("status").output().unwrap();
    assert_eq!(
        outcome(&after, 0)["data"]["config"],
        path.canonicalize().unwrap().to_str().unwrap()
    );
    let mismatch = command()
        .args(["login", "--profile", "work", "--environment", "staging"])
        .output()
        .unwrap();
    assert_eq!(outcome(&mismatch, 2)["error"]["code"], "invalid_argument");
}

#[test]
fn account_revocation_requires_consent_before_using_the_account() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "whalerein_cloud");
    let result = invocation(&config)
        .args(["account", "revoke-all-sessions"])
        .output()
        .unwrap();
    let value = outcome(&result, 2);
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--yes"));
}

#[test]
fn invitation_stdin_is_exclusive_and_redacted() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let mut child = invocation(&config)
        .args(["--yes", "host", "connect", "--invite-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let fixture = b"not-a-valid-invitation-fixture";
    child.stdin.take().unwrap().write_all(fixture).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(!result
        .stdout
        .windows(fixture.len())
        .any(|part| part == fixture));
    assert!(!result
        .stderr
        .windows(fixture.len())
        .any(|part| part == fixture));
}

#[test]
fn machine_usage_errors_do_not_echo_positional_payloads() {
    let result = binary()
        .args([
            "--json",
            "session",
            "send",
            "s",
            "fixture-payload",
            "unexpected",
        ])
        .output()
        .unwrap();
    let value = outcome(&result, 2);
    assert_eq!(value["error"]["code"], "invalid_argument");
    assert!(!String::from_utf8_lossy(&result.stdout).contains("fixture-payload"));
}

#[test]
fn fresh_operation_list_does_not_initialize_state() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let result = invocation(&config)
        .args(["operation", "list"])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["data"]["sends"], serde_json::json!([]));
    assert!(!temp.path().join("instance").exists());
}

#[test]
fn version_is_available_without_reading_configuration() {
    let config = tempfile::tempdir().unwrap().path().join("missing.toml");
    let formatted = invocation(&config).arg("--version").output().unwrap();
    let value = outcome(&formatted, 0);
    assert!(value["data"]["version"]
        .as_str()
        .unwrap()
        .starts_with("whalerein "));
    let plain = binary()
        .arg("--config")
        .arg(config)
        .arg("--version")
        .output()
        .unwrap();
    assert!(plain.status.success());
    assert!(String::from_utf8(plain.stdout)
        .unwrap()
        .starts_with("whalerein "));
}

#[test]
fn plain_usage_diagnostics_use_stderr_and_redact_extra_arguments() {
    let result = binary()
        .args([
            "session",
            "send",
            "id",
            "fixture-private-marker",
            "unexpected",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(stderr.contains("--help"));
    assert!(!stderr.contains("fixture-private-marker"));
}

#[test]
fn help_discovers_reasoning_history_and_download_surface() {
    let help = binary().arg("--help").output().unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("--show-reasoning"), "{help}");
    let session_help = binary()
        .args(["--json", "session", "--help"])
        .output()
        .unwrap();
    let session_help = outcome(&session_help, 0)["data"]["help"]
        .as_str()
        .unwrap()
        .to_owned();
    for fragment in ["history", "download"] {
        assert!(
            session_help.contains(fragment),
            "{fragment}: {session_help}"
        );
    }
    let history = binary()
        .args(["--json", "session", "history", "--help"])
        .output()
        .unwrap();
    let value = outcome(&history, 0);
    let text = value["data"]["help"].as_str().unwrap();
    for fragment in ["--cache", "--continuation", "--message", "--max-messages"] {
        assert!(text.contains(fragment), "{fragment}: {text}");
    }
    let download = binary()
        .args(["--json", "session", "download", "--help"])
        .output()
        .unwrap();
    let value = outcome(&download, 0);
    let text = value["data"]["help"].as_str().unwrap();
    assert!(text.contains("--to"), "{text}");
    assert!(text.contains("<SESSION_ID> <REFERENCE>"), "{text}");
    assert!(text.contains("--force"), "{text}");
    assert!(text.contains("--timeout"), "{text}");
}

fn attachment_fixture(
    destination: &Path,
) -> (
    tokio::runtime::Runtime,
    tempfile::TempDir,
    PathBuf,
    whalerein_core::api::test_support::FakeAccess,
) {
    use whalerein_core::api::test_support::FakeAttachmentObject;

    let fixture = paired_binary();
    std::fs::create_dir(destination).unwrap();
    fixture
        .3
        .host
        .lock()
        .unwrap()
        .put_attachment(FakeAttachmentObject::new(
            "session-1",
            "attachment-1",
            "note.txt",
            b"verified bytes".to_vec(),
        ));
    fixture
}

fn download_args(destination: &Path) -> Vec<String> {
    [
        "session",
        "download",
        "session-1",
        "attachment-1",
        "--host",
        "host-1",
        "--to",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain(std::iter::once(destination.to_str().unwrap().to_owned()))
    .collect()
}

#[test]
fn download_saves_verified_bytes_with_one_envelope_and_progress_on_stderr() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("downloads");
    let (_runtime, _fixture, config, access) = attachment_fixture(&destination);
    let args = download_args(&destination);
    let result = invocation(&config).args(&args).output().unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["command"], "session.download");
    assert_eq!(value["data"]["reference"], "attachment-1");
    assert_eq!(value["data"]["name"], "note.txt");
    assert_eq!(value["data"]["bytes"], 14);
    assert_eq!(value["data"]["verified"], true);
    assert_eq!(value["data"]["media_type"], "application/octet-stream");
    assert_eq!(
        Path::new(value["data"]["path"].as_str().unwrap()),
        destination.join("note.txt")
    );
    assert_eq!(
        std::fs::read(destination.join("note.txt")).unwrap(),
        b"verified bytes"
    );
    assert_eq!(
        value["data"]["sha256"],
        "186287b2d987891f027b4bc8baaf621a3e5a4a73ec78e04b0f65dc309b1ccc03"
    );
    assert_eq!(access.host.lock().unwrap().attachment_open_calls, 1);

    // Progress is structured stderr, never mixed into the single stdout envelope.
    let stderr = String::from_utf8(result.stderr).unwrap();
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.len() >= 2, "{events:?}");
    assert!(events
        .iter()
        .all(|event| event["event"] == "download_progress"));
    assert_eq!(events[0]["received"], 0);
    assert_eq!(events[0]["total"], 14);
    assert_eq!(events.last().unwrap()["received"], 14);
    assert!(!stderr.contains("note.txt"));
    assert!(!stderr.contains(destination.to_str().unwrap()));
    assert!(!String::from_utf8(result.stdout)
        .unwrap()
        .contains("download_progress"));
}

#[test]
fn human_download_keeps_progress_on_stderr_and_success_on_stdout() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("downloads");
    let (_runtime, _fixture, config, _access) = attachment_fixture(&destination);
    let args = download_args(&destination);
    let result = human_invocation(&config).args(&args).output().unwrap();
    assert_eq!(result.status.code(), Some(0), "{result:?}");
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains("Saved: "), "{stdout}");
    assert!(stdout.contains("Verified: yes"), "{stdout}");
    assert!(stdout.contains("SHA-256: "), "{stdout}");
    assert!(!stdout.contains("whalerein/client/v1"), "{stdout}");
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(stderr.lines().count(), 2, "{stderr}");
    assert!(stderr.lines().all(|line| line.starts_with("Progress: ")));
    assert!(stderr.ends_with("(100%)\n"), "{stderr}");
}

#[test]
fn download_failure_is_one_envelope_that_touches_no_file() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("downloads");
    let (_runtime, _fixture, config, access) = attachment_fixture(&destination);
    access.host.lock().unwrap().attachment_unsupported = true;
    let args = download_args(&destination);
    let result = invocation(&config).args(&args).output().unwrap();
    let value = outcome(&result, 9);
    assert_eq!(value["command"], "session.download");
    assert_eq!(value["error"]["code"], "unsupported_capability");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("No bytes were read"), "{message}");
    assert!(message.contains("session history session-1"), "{message}");
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 0);
    // The failed stage is a bounded warning event; no progress or path leaks.
    let stderr = String::from_utf8(result.stderr).unwrap();
    let event: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(event["event"], "attachment_transfer");
    assert_eq!(event["stage"], "download_open");
    assert_eq!(event["outcome"], "failed");
    assert!(!stderr.contains("note.txt"));
    assert!(!stderr.contains(destination.to_str().unwrap()));
}

#[test]
fn verbose_download_reports_core_stages_without_changing_stdout() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("downloads");
    let (_runtime, _fixture, config, _access) = attachment_fixture(&destination);
    let args = download_args(&destination);
    let result = invocation(&config)
        .args(["--verbose"])
        .args(&args)
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["data"]["verified"], true);
    let stderr = String::from_utf8(result.stderr).unwrap();
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let stages: Vec<&str> = events
        .iter()
        .filter(|event| event["event"] == "operation_diagnostic")
        .filter_map(|event| event["stage"].as_str())
        .collect();
    for stage in [
        "download_open",
        "download_admission",
        "download_verify",
        "download_commit",
    ] {
        assert!(stages.contains(&stage), "{stage}: {stages:?}");
    }
    assert!(events
        .iter()
        .any(|event| event["event"] == "download_progress"));
    assert!(!String::from_utf8(result.stdout)
        .unwrap()
        .contains("operation_diagnostic"));
}

#[test]
fn history_without_a_pairing_is_a_single_error_envelope() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let result = invocation(&config)
        .args(["session", "history", "session-1"])
        .output()
        .unwrap();
    let value = outcome(&result, 4);
    assert_eq!(value["command"], "session.history");
    assert_eq!(value["error"]["code"], "not_paired");
    assert!(result.stderr.is_empty());
}

fn routed_instance(id: &str, online: bool) -> whalerein_proto::SourceInstance {
    whalerein_proto::SourceInstance {
        agent_id: id.into(),
        product: "codex".into(),
        name: format!("{id} workstation"),
        availability: if online {
            whalerein_proto::SourceAvailability::SourceOnline as i32
        } else {
            whalerein_proto::SourceAvailability::SourceOffline as i32
        },
        checked: true,
        store_scope: "isolated".into(),
        status: if online { "ready" } else { "offline" }.into(),
        capabilities: Some(whalerein_proto::SourceCapabilities {
            history: true,
            live_text: true,
            approvals: true,
            model_selection: true,
            session_fork: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn host_show_reports_live_agents_and_client_count_without_device_identity() {
    let (_runtime, _temp, config, access) = paired_binary();
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.sources = vec![
            routed_instance("agent-a", true),
            routed_instance("agent-b", true),
        ];
        let mut snapshot: serde_json::Value = serde_json::from_str(
            &whalerein_core::api::test_support::default_runtime_snapshot_json(),
        )
        .unwrap();
        snapshot["connected_clients"] = serde_json::json!(1);
        snapshot["clients"] = serde_json::json!([{"device_id":"owner-only-fixture"}]);
        host.runtime_snapshot = Some(snapshot.to_string());
    }
    let result = invocation(&config)
        .args(["host", "show", "--host", "host-1"])
        .output()
        .unwrap();
    let view = outcome(&result, 0);
    assert_eq!(view["command"], "host.show");
    assert_eq!(view["data"]["connected_clients"], 1);
    assert_eq!(view["data"]["agents"].as_array().unwrap().len(), 2);
    assert!(!view.to_string().contains("owner-only-fixture"));
}

#[test]
fn agent_catalog_lists_names_and_separates_stable_and_incarnation_ids() {
    let (_runtime, _temp, config, access) = paired_binary();
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.sources = vec![
            routed_instance("inst-a", true),
            routed_instance("inst-b", true),
        ];
        host.sources[0].current_instance_id = Some("incarnation-a".into());
    }
    let result = invocation(&config)
        .args(["agent", "list", "--host", "host-1"])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["command"], "agent.list");
    let agents = value["data"]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    assert_eq!(agents[0]["agent_id"], "inst-a");
    assert_eq!(agents[0]["name"], "inst-a workstation");
    assert_eq!(agents[0]["status"], "ready");
    assert!(agents[0].get("instance_id").is_none());

    let human = human_invocation(&config)
        .args(["agent", "list", "--host", "host-1"])
        .output()
        .unwrap();
    assert_eq!(human.status.code(), Some(0), "{human:?}");
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("inst-a workstation"), "{text}");
    assert!(text.contains("inst-b workstation"), "{text}");
    assert!(!text.contains("incarnation-a"), "{text}");

    for selector in ["inst-a", "inst-a workstation"] {
        let shown = invocation(&config)
            .args(["agent", "show", selector, "--host", "host-1"])
            .output()
            .unwrap();
        let value = outcome(&shown, 0);
        assert_eq!(value["command"], "agent.show");
        assert_eq!(value["data"]["agent"]["agent_id"], "inst-a");
        assert_eq!(
            value["data"]["agent"]["current_instance_id"],
            "incarnation-a"
        );
    }
    let missing = invocation(&config)
        .args(["agent", "show", "missing", "--host", "host-1"])
        .output()
        .unwrap();
    assert_eq!(outcome(&missing, 3)["error"]["code"], "not_found");
}

#[test]
fn agent_identity_three_agent_cli_journey() {
    let (_runtime, _temp, config, access) = paired_binary();
    let rows = [
        ("0193a1e9-3870-72a3-9401-b4652e2159b8", "DSH · web", "dsh"),
        ("0193a1e9-3870-72a3-9401-b4652e2159b9", "DSH · ops", "dsh"),
        (
            "0193a1e9-3870-72a3-9401-b4652e2159ba",
            "Codex · Studio Mac",
            "codex",
        ),
    ];
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_create_supported = true;
        host.directory_connected_clients = 2;
        host.sources = rows
            .iter()
            .map(|(id, name, product)| {
                let mut entry = routed_instance(id, true);
                entry.name = (*name).into();
                entry.product = (*product).into();
                entry.current_instance_id = Some("opaque-process-id".into());
                entry
            })
            .collect();
    }

    let listed = human_invocation(&config)
        .args(["host", "list"])
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let output = String::from_utf8(listed.stdout).unwrap();
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), 2, "{output}");
    let column = lines[0]
        .split('\t')
        .position(|heading| heading == "AGENTS")
        .unwrap();
    assert_eq!(lines[1].split('\t').nth(column), Some("3"), "{output}");
    let clients_column = lines[0]
        .split('\t')
        .position(|heading| heading == "CLIENTS")
        .unwrap();
    assert_eq!(
        lines[1].split('\t').nth(clients_column),
        Some("2"),
        "{output}"
    );
    let hosts = invocation(&config).args(["host", "list"]).output().unwrap();
    let data = outcome(&hosts, 0);
    let row = &data["data"]["hosts"][0];
    assert_eq!(row["agent_count"], 3);
    assert_eq!(row["connected_clients"], 2);
    for private_key in ["device_id", "device_ids", "clients"] {
        assert!(row.get(private_key).is_none());
    }

    let listed = human_invocation(&config)
        .args(["agent", "list", "--host", "host-1"])
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let output = String::from_utf8(listed.stdout).unwrap();
    let mut lines = output.lines();
    assert_eq!(lines.next(), Some("Host: host-1"));
    let columns: Vec<_> = lines.next().unwrap().split('\t').collect();
    assert_eq!(columns[0], "NAME");
    assert_eq!(columns.last(), Some(&"AGENT ID"));
    let entries: Vec<Vec<_>> = lines.map(|line| line.split('\t').collect()).collect();
    assert_eq!(entries.len(), 3, "{output}");
    for (agent_id, name, _) in rows {
        assert!(
            entries
                .iter()
                .any(|row| row[0] == name && row.last() == Some(&agent_id)),
            "{output}"
        );
        let result = invocation(&config)
            .args(["session", "create", "--host", "host-1", "--agent", agent_id])
            .output()
            .unwrap();
        assert_eq!(outcome(&result, 0)["command"], "session.create");
        let chosen = access
            .host
            .lock()
            .unwrap()
            .last_create_input
            .as_ref()
            .unwrap()
            .agent_id
            .clone();
        assert_eq!(chosen, agent_id);
    }
    // `session create --agent` resolves a stable Agent ID or an exact unique
    // display name; the Host still receives the stable public id.
    let by_name = invocation(&config)
        .args([
            "session",
            "create",
            "--host",
            "host-1",
            "--agent",
            "Codex · Studio Mac",
        ])
        .output()
        .unwrap();
    assert_eq!(outcome(&by_name, 0)["command"], "session.create");
    assert_eq!(
        access
            .host
            .lock()
            .unwrap()
            .last_create_input
            .as_ref()
            .unwrap()
            .agent_id,
        "0193a1e9-3870-72a3-9401-b4652e2159ba"
    );
    assert!(!output.contains("opaque-process-id"), "{output}");
}

#[test]
fn session_create_and_model_catalog_require_an_instance_when_several_are_eligible() {
    let (_runtime, _temp, config, access) = paired_binary();
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_create_supported = true;
        host.sources = vec![
            routed_instance("inst-a", true),
            routed_instance("inst-b", true),
        ];
    }

    let create = invocation(&config)
        .args(["session", "create", "--host", "host-1"])
        .output()
        .unwrap();
    let value = outcome(&create, 2);
    assert_eq!(value["command"], "session.create");
    assert_eq!(value["error"]["code"], "selection_required");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("--agent"));

    let models = invocation(&config)
        .args(["session", "models", "--host", "host-1"])
        .output()
        .unwrap();
    let value = outcome(&models, 2);
    assert_eq!(value["error"]["code"], "selection_required");

    let routed = invocation(&config)
        .args(["session", "models", "--host", "host-1", "--agent", "inst-b"])
        .output()
        .unwrap();
    let value = outcome(&routed, 0);
    assert_eq!(value["command"], "session.models");
    assert_eq!(value["data"]["default_selection"]["provider"], "provider");

    let created = invocation(&config)
        .args(["session", "create", "--host", "host-1", "--agent", "inst-b"])
        .output()
        .unwrap();
    let value = outcome(&created, 0);
    assert_eq!(value["command"], "session.create");
}

#[test]
fn an_unknown_instance_is_a_typed_unavailable_error() {
    let (_runtime, _temp, config, access) = paired_binary();
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_create_supported = true;
        host.sources = vec![routed_instance("inst-a", true)];
    }
    let result = invocation(&config)
        .args([
            "session",
            "create",
            "--host",
            "host-1",
            "--agent",
            "inst-missing",
        ])
        .output()
        .unwrap();
    // Core resolves the selector before dispatch, so an unknown Agent is the
    // typed `instance_unavailable` error (golden exit 8, `resync`) with the
    // Agent-list guidance, not a raw Host transport `unavailable`.
    let value = outcome(&result, 8);
    assert_eq!(value["error"]["code"], "instance_unavailable");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("inst-missing"));
}

#[test]
fn session_list_shows_origin_instance_in_human_and_json_output() {
    let (_runtime, _temp, config, access) = paired_binary();
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.sessions = vec![whalerein_proto::SessionSummary {
            session_id: "public-a".into(),
            title: "Release".into(),
            cwd: "/work".into(),
            updated_at_unix_ms: 10,
            running: false,
            agent_available: true,
            instance_id: "inst-a".into(),
            source_capabilities: Some(whalerein_proto::SourceCapabilities {
                model_selection: true,
                ..Default::default()
            }),
            ..Default::default()
        }];
    }
    let human = human_invocation(&config)
        .args(["session", "list", "--host", "host-1"])
        .output()
        .unwrap();
    assert_eq!(human.status.code(), Some(0), "{human:?}");
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("AGENT"), "{text}");
    assert!(text.contains("inst-a"), "{text}");

    let json = invocation(&config)
        .args(["session", "list", "--host", "host-1"])
        .output()
        .unwrap();
    let value = outcome(&json, 0);
    assert_eq!(value["data"]["sessions"][0]["instance_id"], "inst-a");
}

fn paired_binary() -> (
    tokio::runtime::Runtime,
    tempfile::TempDir,
    PathBuf,
    whalerein_core::api::test_support::FakeAccess,
) {
    paired_binary_with(|command, root| {
        #[cfg(unix)]
        command.arg("--secrets-dir").arg(root.join("test-secrets"));
        let _ = (command, root);
    })
}

fn paired_binary_with(
    configure: impl FnOnce(&mut Command, &Path),
) -> (
    tokio::runtime::Runtime,
    tempfile::TempDir,
    PathBuf,
    whalerein_core::api::test_support::FakeAccess,
) {
    use whalerein_core::api::test_support::FakeAccess;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let mut command = bare_invocation(&config);
    configure(&mut command, temp.path());
    let mut pairing = command
        .args(["--yes", "host", "connect", "--invite-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pairing
        .stdin
        .take()
        .unwrap()
        .write_all(access.pairing_uri().as_bytes())
        .unwrap();
    let paired = pairing.wait_with_output().unwrap();
    assert_eq!(paired.status.code(), Some(0), "{paired:?}");
    (runtime, temp, config, access)
}

#[cfg(unix)]
#[test]
fn question_answers_consume_structured_stdin_before_submission() {
    let (_runtime, temp, config, access) = paired_binary_with(|command, root| {
        command.arg("--secrets-dir").arg(root.join("credentials"));
    });
    let directory = temp.path().join("credentials");

    let answer = |input: &[u8]| {
        let mut child = bare_invocation(&config)
            .arg("--secrets-dir")
            .arg(&directory)
            .args([
                "session",
                "question",
                "answer",
                "session-1",
                "batch-1",
                "--epoch",
                "epoch",
                "--version",
                "1",
                "--digest",
                &"07".repeat(32),
                "--phase",
                "QUESTION_CONTINUED",
                "--input",
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    };

    for input in [b"".as_slice(), b"{invalid json"] {
        let result = outcome(&answer(input), 2);
        assert_eq!(result["error"]["code"], "invalid_argument");
        assert_eq!(
            result["data"],
            serde_json::json!({"target": {"host_id": "host-1", "session_id": "session-1"}}),
        );
        assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    }
    let result = outcome(&answer(br#"{"answers":[{"id":"q","selected":["A"]}]}"#), 0);
    assert_eq!(
        result["data"]["question_receipt"]["phase"],
        "QUESTION_REPLY_QUEUED"
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[test]
fn approval_refusals_name_the_refresh_command_on_the_error_stream() {
    let (_runtime, _temp, config, access) = paired_binary();
    let digest = "01".repeat(32);
    let approval_args = [
        "session",
        "approval",
        "approve",
        "approval-1",
        "--digest",
        digest.as_str(),
        "--version",
        "1",
        "--host",
        "host-1",
    ];
    for (code, action, needle) in [
        (
            whalerein_proto::ErrorCode::ApprovalExpired,
            "refresh",
            "expired",
        ),
        (
            whalerein_proto::ErrorCode::ApprovalAlreadyResolved,
            "refresh",
            "already resolved elsewhere",
        ),
        (
            whalerein_proto::ErrorCode::ApprovalUnavailable,
            "retry",
            "cannot be resolved right now",
        ),
    ] {
        access.host.lock().unwrap().approval_error = Some(code);
        let result = invocation(&config).args(approval_args).output().unwrap();
        let value = outcome(&result, 8);
        assert_eq!(value["command"], "session.approval.approve");
        assert_eq!(value["error"]["code"], code.as_str_name(), "{value}");
        assert_eq!(value["error"]["action"], action, "{value}");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("whalerein session approval list <session-id>"),
            "{code:?}: {message}"
        );
        assert!(message.contains(needle), "{code:?}: {message}");
    }
    // The same refusal in human mode is one stderr diagnostic with no stdout.
    access.host.lock().unwrap().approval_error =
        Some(whalerein_proto::ErrorCode::ApprovalAlreadyResolved);
    let human = human_invocation(&config)
        .args(approval_args)
        .output()
        .unwrap();
    assert_eq!(human.status.code(), Some(8), "{human:?}");
    assert!(human.stdout.is_empty(), "{human:?}");
    let stderr = String::from_utf8(human.stderr).unwrap();
    assert!(stderr.contains("(approval_already_resolved)"), "{stderr}");
    assert!(
        stderr.contains("whalerein session approval list <session-id>"),
        "{stderr}"
    );
    assert!(stderr.contains("already resolved elsewhere"), "{stderr}");
}

#[test]
fn standalone_pairing_refusals_name_the_fresh_invitation() {
    for (status, code, exit, action) in [
        (
            whalerein_proto::PairingClaimStatus::Rejected,
            "approval_rejected",
            4,
            "restart_pairing",
        ),
        (
            whalerein_proto::PairingClaimStatus::Expired,
            "expired",
            7,
            "retry",
        ),
    ] {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let access = runtime.block_on(FakeAccess::start());
        access.host.lock().unwrap().standalone_pairing_status = Some(status);
        let temp = tempfile::tempdir().unwrap();
        let config = selected(temp.path(), "standalone");
        let mut pairing = invocation(&config)
            .args(["--yes", "host", "connect", "--invite-stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        pairing
            .stdin
            .take()
            .unwrap()
            .write_all(access.pairing_uri().as_bytes())
            .unwrap();
        let result = pairing.wait_with_output().unwrap();
        let value = outcome(&result, exit);
        assert_eq!(value["command"], "host.connect", "{code}: {value}");
        assert_eq!(value["error"]["code"], code, "{value}");
        assert_eq!(value["error"]["action"], action, "{value}");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains("fresh invitation"), "{code}: {message}");
        assert!(
            message.contains("host connect --invite-stdin"),
            "{code}: {message}"
        );
    }
}

#[cfg(unix)]
#[test]
fn secrets_dir_persists_credentials_across_cli_processes() {
    use std::os::unix::fs::PermissionsExt;

    let (_runtime, temp, config, _access) = paired_binary_with(|command, root| {
        command.arg("--secrets-dir").arg(root.join("credentials"));
    });
    let directory = temp.path().join("credentials");
    let result = bare_invocation(&config)
        .args(["session", "history", "session-1", "--secrets-dir"])
        .arg(&directory)
        .output()
        .unwrap();
    assert_eq!(outcome(&result, 0)["data"]["source"], "online");

    assert_eq!(
        directory.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    let files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    assert!(!files.is_empty());
    for file in files {
        let metadata = file.metadata().unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn host_status_probes_the_local_connection_without_a_watch() {
    use whalerein_core::api::test_support::FakeAccess;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    // FakeAccess carries its own in-process WebSocket relay URL in the pairing URI.
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let mut pairing = invocation(&config)
        .args(["--yes", "host", "connect", "--invite-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    pairing
        .stdin
        .take()
        .unwrap()
        .write_all(access.pairing_uri().as_bytes())
        .unwrap();
    let paired = pairing.wait_with_output().unwrap();
    assert_eq!(paired.status.code(), Some(0), "{paired:?}");
    let host_id = access.host.lock().unwrap().host_id.clone();

    // No watch, no session: the probe is the only thing that ran.
    let result = invocation(&config)
        .args(["host", "status", "--host", &host_id])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["data"]["host_id"], host_id.as_str());
    assert_eq!(value["data"]["connection"]["state"], "connected");
    assert_eq!(value["data"]["connection"]["observed"], "live");
}

#[test]
fn host_status_reports_an_unavailable_probe_with_its_code_not_a_guess() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let result = invocation(&config)
        .args(["host", "status", "--host", "host-1"])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["data"]["host_id"], "host-1");
    assert_eq!(value["data"]["connection"]["state"], "unavailable");
    assert_eq!(value["data"]["connection"]["code"], "not_paired");
    assert_eq!(value["data"]["connection"]["observed"], "unavailable");
    assert_eq!(value["data"]["connection"]["since_unix_ms"], Value::Null);
}

#[test]
fn verbose_history_separates_structured_stderr_from_one_stdout_envelope() {
    let (_runtime, _temp, config, _access) = paired_binary();

    let history = invocation(&config)
        .args(["--verbose", "session", "history", "session-1"])
        .output()
        .unwrap();
    let value = outcome(&history, 0);
    assert_eq!(value["command"], "session.history");
    assert_eq!(value["data"]["source"], "online");
    assert_eq!(value["data"]["messages"][0]["message_id"], "message-1");

    let stderr = String::from_utf8(history.stderr).unwrap();
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events.iter().any(|event| {
            event["event"] == "operation_diagnostic" && event["stage"] == "history_page"
        }),
        "{events:?}"
    );
    assert!(events.iter().all(|event| event["trace_id"].is_string()));
    assert!(!stderr.contains("message-1"));
}

#[test]
fn verbose_send_reports_confirmed_input_and_read_stages_without_changing_stdout() {
    use whalerein_proto::MessageReplyState;

    let (_runtime, _temp, config, access) = paired_binary();

    access.host.lock().unwrap().message_reply_state =
        Some(MessageReplyState::MessageReplyInputRequired);
    let input = invocation(&config)
        .args(["--verbose", "session", "send", "session-1", "Hello"])
        .output()
        .unwrap();
    let value = outcome(&input, 0);
    assert_eq!(value["data"]["reply"]["state"], "input_required");
    assert_eq!(value["data"]["reply"]["kinds"][0], "approval");
    assert_eq!(value["data"]["input_kinds"][0], "approval");
    let stderr = String::from_utf8(input.stderr).unwrap();
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        events.iter().any(|event| {
            event["event"] == "operation_diagnostic" && event["stage"] == "send_input"
        }),
        "{events:?}"
    );
    assert!(!stderr.contains("Hello"));

    access.host.lock().unwrap().message_reply_state = None;
    access.host.lock().unwrap().history_messages.clear();
    let path = config.with_file_name("message.txt");
    std::fs::write(&path, "Hello again\nSecond line").unwrap();
    let failed = invocation(&config)
        .args(["--verbose", "session", "send", "session-1", "--file"])
        .arg(path)
        .output()
        .unwrap();
    let value = outcome(&failed, 0);
    assert_eq!(value["data"]["reply"]["state"], "committed");
    assert!(value["data"]["reference"].is_string());
    assert_eq!(value["data"]["read_error"], "not_found");
    let stderr = String::from_utf8(failed.stderr).unwrap();
    let events: Vec<Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    for (stage, outcome) in [
        ("send_reply_confirmed", "confirmed"),
        ("send_reply_read", "failed"),
    ] {
        assert!(
            events.iter().any(|event| {
                event["event"] == "operation_diagnostic"
                    && event["stage"] == stage
                    && event["outcome"] == outcome
            }),
            "{stage}: {events:?}"
        );
    }
    assert!(!stderr.contains("Hello again"));
}

#[test]
fn managed_profiles_reject_conflicting_selection_and_invalid_names() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let managed = |args: &[&str]| {
        let mut command = binary();
        command
            .env("HOME", temp.path())
            .env("USERPROFILE", temp.path())
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    };

    // Selecting a profile twice (subcommand plus `--config`) is a usage error.
    let twice = managed(&[
        "--config",
        config.to_str().unwrap(),
        "profile",
        "use",
        "work",
    ]);
    assert_eq!(outcome(&twice, 2)["error"]["code"], "invalid_argument");

    // `--environment` names a managed profile, never an existing file.
    let environment = managed(&[
        "--config",
        config.to_str().unwrap(),
        "login",
        "--environment",
        "local",
    ]);
    assert_eq!(
        outcome(&environment, 2)["error"]["code"],
        "invalid_argument"
    );

    // A name that is not a managed profile identifier never reaches a client.
    let invalid = managed(&["--profile", "Bad_Name", "status"]);
    assert_eq!(outcome(&invalid, 2)["error"]["code"], "invalid_argument");

    // A fresh named profile is composed before the sign-in attempt. Point the
    // secret store at an unusable path so the attempt stops deterministically
    // before any network call; the created profile file still proves the
    // managed profile path was composed rather than reused.
    #[cfg(unix)]
    {
        let blocked_secrets = temp.path().join("blocked-secrets");
        std::fs::write(&blocked_secrets, b"not a directory").unwrap();
        let login = managed(&[
            "--secrets-dir",
            blocked_secrets.join("nested").to_str().unwrap(),
            "login",
            "--environment",
            "local",
        ]);
        let value = outcome(&login, 1);
        assert_eq!(value["error"]["code"], "security_error");
        assert!(temp
            .path()
            .join(".whalerein")
            .join("profiles")
            .join("local")
            .join("config.toml")
            .is_file());
    }
}

#[test]
fn a_missing_named_profile_reports_the_required_sign_in() {
    let temp = tempfile::tempdir().unwrap();
    let managed = |args: &[&str]| {
        let mut command = binary();
        command
            .env("HOME", temp.path())
            .env("USERPROFILE", temp.path())
            .arg("--json")
            .args(args)
            .output()
            .unwrap()
    };

    // A command that needs a Host cannot run without a signed-in profile.
    let blocked = managed(&["--profile", "work", "session", "list"]);
    let value = outcome(&blocked, 4);
    assert_eq!(value["error"]["code"], "authentication_required");
    // Exit band 4 is a re-authentication outcome, so the machine action must
    // say "reauth" rather than blaming a retryable transport failure.
    assert_eq!(value["error"]["action"], "reauth");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("whalerein login"));
    assert!(!temp
        .path()
        .join(".whalerein/profiles/work/config.toml")
        .exists());

    // `status` is readable without signing in and names the same next step.
    let status = managed(&["--profile", "work", "status"]);
    let value = outcome(&status, 0);
    assert_eq!(value["data"]["account_state"], "signed_out");
}

// The deterministic scenario catalog is compiled in: listing it needs no
// profile, Core, secret store or network, so it must answer on a fresh install
// before any sign-in.
#[test]
fn app_scenarios_lists_the_catalog_before_sign_in() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("missing.toml");
    let result = bare_invocation(&config)
        .args(["app", "scenarios"])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    let scenarios = value["data"]["scenarios"]
        .as_array()
        .expect("scenario catalog");
    assert!(!scenarios.is_empty(), "{value}");
    assert!(scenarios
        .iter()
        .any(|scenario| scenario["id"] == "conversation.running-tools"));
}

#[test]
fn an_unreadable_active_profile_pointer_is_a_configuration_error() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join(".whalerein/active-profile")).unwrap();
    let mut command = binary();
    let result = command
        .env("HOME", temp.path())
        .env("USERPROFILE", temp.path())
        .arg("--json")
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(
        outcome(&result, 2)["error"]["code"],
        "invalid_configuration"
    );
}

#[test]
fn usage_errors_name_the_grammar_without_echoing_arguments() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let usage = |args: &[&str]| {
        let mut command = binary();
        command
            .arg("--config")
            .arg(&config)
            .args(args)
            .output()
            .unwrap()
    };

    // A bare invocation prints help instead of an error message.
    let bare = usage(&[]);
    assert_eq!(bare.status.code(), Some(2), "{bare:?}");
    assert!(String::from_utf8_lossy(&bare.stderr).contains("Usage:"));

    let missing = usage(&["session", "send"]);
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Missing required arguments"));

    let invalid = usage(&["session", "list", "--limit", "0"]);
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Invalid argument value."));

    let unknown = usage(&["session", "list", "--nope"]);
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("Unknown argument."));

    let suggestion = usage(&["sesion", "list"]);
    let stderr = String::from_utf8_lossy(&suggestion.stderr).to_string();
    assert!(stderr.contains("Unknown command."), "{stderr}");
    assert!(stderr.contains("Did you mean"), "{stderr}");
}

#[test]
fn selecting_a_profile_that_does_not_exist_names_the_login_command() {
    let temp = tempfile::tempdir().unwrap();
    let mut command = binary();
    let result = command
        .env("HOME", temp.path())
        .env("USERPROFILE", temp.path())
        .arg("--json")
        .args(["profile", "use", "missing"])
        .output()
        .unwrap();
    let value = outcome(&result, 3);
    assert_eq!(value["error"]["code"], "not_found");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Create it with `whalerein login --profile NAME --environment ENV`."));
    assert!(!temp
        .path()
        .join(".whalerein/profiles/missing/config.toml")
        .exists());
}

#[test]
fn an_invitation_from_stdin_is_bounded_and_never_empty() {
    let temp = tempfile::tempdir().unwrap();
    let config = selected(temp.path(), "standalone");
    let connect = || {
        let mut command = invocation(&config);
        command.args(["--yes", "host", "connect", "--invite-stdin"]);
        command
    };

    // Empty standard input is a usage error, not a pairing attempt.
    let empty = connect().stdin(Stdio::null()).output().unwrap();
    let value = outcome(&empty, 2);
    assert_eq!(value["error"]["code"], "invalid_argument");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("standard input did not contain a pairing URI"));

    // An oversized invitation is rejected before parsing.
    let oversized = connect()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut oversized = oversized;
    oversized
        .stdin
        .take()
        .unwrap()
        .write_all(&vec![b'a'; 16 * 1024 + 1])
        .unwrap();
    let result = oversized.wait_with_output().unwrap();
    let value = outcome(&result, 2);
    assert_eq!(value["error"]["code"], "invalid_argument");
    assert!(value["error"]["message"]
        .as_str()
        .unwrap()
        .contains("invitation exceeds the input limit"));
}

/// The executable's `app --json` projection must carry the same `HostRow`
/// document mobile decodes. A deterministic scenario needs no profile, so this
/// pins the published stdout shape without touching local config or secrets.
#[test]
fn app_json_projects_host_identity_for_mobile_parity() {
    let result = binary()
        .args([
            "app",
            "--scenario",
            "conversation.idle-ready",
            "snapshot",
            "--store",
            "shell",
            "--json",
        ])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["data"]["schema"], "whalerein/app-state/v1");
    let host = &value["data"]["snapshot"]["state"]["hosts"][0];
    assert_eq!(host["host_id"], "host-local");
    assert_eq!(host["fingerprint"], "fingerprint");
    assert!(
        host.get("access_origin").is_none(),
        "Cloud rows carry no Standalone origin: {host}"
    );
}

/// Completion only describes the parser, so it must succeed without a profile,
/// a sign-in or a readable configuration file.
#[test]
fn completion_generates_non_empty_scripts_for_zsh_bash_fish() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("no-profile-here.toml");
    for shell in ["zsh", "bash", "fish"] {
        let result = binary()
            .arg("--config")
            .arg(&missing)
            .args(["completion", shell])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(0), "{shell}: {result:?}");
        assert!(result.stderr.is_empty(), "{shell}: {result:?}");
        let script = String::from_utf8(result.stdout).unwrap();
        assert!(!script.trim().is_empty(), "{shell}");
        assert!(script.contains("whalerein"), "{shell}");
        assert!(!script.contains('\u{1b}'), "{shell}");
    }
    // Every other generator shell is offered too.
    for shell in ["elvish", "powershell"] {
        let result = binary().args(["completion", shell]).output().unwrap();
        assert_eq!(result.status.code(), Some(0), "{shell}: {result:?}");
        assert!(!result.stdout.is_empty(), "{shell}");
    }
}

/// `--json` and a raw script would be two representations of one stdout stream,
/// so the combination is rejected with the documented argument band.
#[test]
fn completion_rejects_json_flag_with_exit_2() {
    for args in [
        ["--json", "completion", "bash"],
        ["completion", "bash", "--json"],
    ] {
        let result = binary().args(args).output().unwrap();
        let value = outcome(&result, 2);
        assert_eq!(value["command"], "completion", "{args:?}");
        assert_eq!(value["error"]["code"], "invalid_argument", "{args:?}");
        assert!(value["data"].is_null(), "{args:?}");
        assert!(value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--json is not supported"));
    }
}

/// `app --json` must also carry the Phase 2 remote push projection so the CLI
/// stays byte-parity with the mobile shells. It is content-free: presence
/// booleans only, no token.
#[test]
fn app_json_projects_the_remote_push_registration_shape() {
    let result = binary()
        .args([
            "app",
            "--scenario",
            "conversation.idle-ready",
            "snapshot",
            "--store",
            "shell",
            "--json",
        ])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    let push = &value["data"]["snapshot"]["state"]["push"];
    assert!(push.is_object(), "missing push projection: {push}");
    assert_eq!(push["registration"], serde_json::Value::Null);
    assert_eq!(push["sync_pending"], false);
    assert_eq!(push["registration_ready"], false);
    assert_eq!(push["live_activity"], serde_json::Value::Null);
    assert!(push.get("device_token").is_none());
}

#[test]
fn profile_list_runs_without_core_and_rejects_explicit_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let staging = home.join(".whalerein").join("profiles").join("staging");
    let prod = home.join(".whalerein").join("profiles").join("production");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::create_dir_all(&prod).unwrap();
    std::fs::write(
        staging.join("config.toml"),
        "version = 1\nservice = \"whalerein_cloud\"\ncloud_environment = \"staging\"\ndata_dir = \"./state\"\n",
    )
    .unwrap();
    std::fs::write(
        prod.join("config.toml"),
        "version = 1\nservice = \"whalerein_cloud\"\ndata_dir = \"./state\"\n",
    )
    .unwrap();
    std::fs::write(home.join(".whalerein").join("active-profile"), "staging\n").unwrap();

    let result = binary()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .args(["--json", "profile", "list"])
        .output()
        .unwrap();
    let value = outcome(&result, 0);
    assert_eq!(value["command"], "profile.list");
    assert_eq!(value["data"]["active"], "staging");
    let profiles = value["data"]["profiles"].as_array().unwrap();
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0]["name"], "production");
    assert_eq!(profiles[0]["active"], false);
    assert_eq!(profiles[1]["name"], "staging");
    assert_eq!(profiles[1]["active"], true);

    let rejected = binary()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .args([
            "--json",
            "--config",
            prod.join("config.toml").to_str().unwrap(),
            "profile",
            "list",
        ])
        .output()
        .unwrap();
    let error = outcome(&rejected, 2);
    assert_eq!(error["error"]["code"], "invalid_argument");
}
