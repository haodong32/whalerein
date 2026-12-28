//! Local profile lazy start against a re-executed stdio fake App Server.
//!
//! The adapter never shares a daemon: attaching the default local candidate
//! spawns `codex app-server --listen stdio://` with `CODEX_HOME` pointing at the
//! configured home, and dropping the connection reaps that child. These cases
//! drive the real spawn path against a fake NDJSON server; no real Codex binary
//! or network endpoint is contacted.

// The fake App Server is a shell wrapper plus a Unix process table probe.
#![cfg(unix)]

mod support;

use std::path::Path;
use std::time::Duration;

use support::*;
use whalerein_hub_codex::{AgentAdapter, CodexAdapter, CodexAdapterConfig, InstallState};

/// Build a local-profile adapter plus the PID file its fake child writes.
fn local_adapter(
    directory: &Path,
    home: &Path,
    options: &FakeLocalOptions,
    allow_unverified_version: bool,
) -> (CodexAdapter, std::path::PathBuf) {
    let fixture = fake_local_binary(directory, options);
    let adapter = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(fixture.binary),
        codex_home: Some(home.to_path_buf()),
        label: "Local Codex".into(),
        externals: Vec::new(),
        allow_unverified_version,
        request_timeout: Duration::from_secs(5),
        approval_ttl: Duration::from_secs(60),
        launch_timeout: Duration::from_secs(5),
    });
    (adapter, fixture.pid_file)
}

async fn local_candidate(adapter: &CodexAdapter) -> whalerein_hub_codex::AgentCandidate {
    let mut candidates = adapter.discover().await.expect("discovery");
    assert_eq!(
        candidates.len(),
        1,
        "the local profile is the only candidate"
    );
    candidates.remove(0)
}

fn process_alive(pid: u32) -> bool {
    // `kill(pid, 0)` performs the permission/existence check without sending a
    // signal; ESRCH means the child was reaped.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

async fn recorded_pid(path: &Path) -> u32 {
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                return pid;
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the fake local App Server did not record its pid in {path:?}");
}

async fn wait_until_reaped(pid: u32) {
    for _ in 0..250 {
        if !process_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("dropping the connection left child process {pid} running");
}

#[tokio::test]
async fn local_attach_spawns_the_child_with_the_configured_home_and_reaps_it_on_drop() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("codex-home");
    std::fs::create_dir(&home).unwrap();
    let (adapter, pid_file) =
        local_adapter(directory.path(), &home, &FakeLocalOptions::default(), false);

    let candidate = local_candidate(&adapter).await;
    assert_eq!(candidate.endpoint.descriptor, "local-stdio");
    assert_eq!(candidate.profile, "local");
    assert_eq!(candidate.install, InstallState::Installed);
    assert!(
        !candidate.live,
        "a lazily started profile is never already live"
    );
    assert!(adapter.can_start(&candidate));

    let attached = adapter.attach(&candidate).await.expect("local attach");
    assert_eq!(
        attached.identity.store,
        whalerein_hub::types::StoreKind::Isolated
    );
    assert!(attached.features.live_text);
    assert!(attached.features.tool_activity);
    assert!(attached.features.questions_read);
    assert!(attached
        .capabilities
        .contains(&whalerein_hub::types::OperationKind::Send));

    // Attach only succeeds when the child's reported `codexHome` equals the
    // configured home. The fake reports the `CODEX_HOME` the adapter launched
    // it with, so this proves the spawn passed the configured home through.
    let page = attached
        .connection
        .list_sessions(None)
        .await
        .expect("the lazily started child serves thread/list");
    assert_eq!(
        page.completeness,
        whalerein_hub::types::Completeness::Complete
    );
    assert!(page.sessions.is_empty());

    let pid = recorded_pid(&pid_file).await;
    assert!(process_alive(pid), "the fake App Server child is running");

    drop(attached);
    wait_until_reaped(pid).await;
}

#[tokio::test]
async fn local_attach_asks_the_user_to_log_in_when_the_profile_is_unauthenticated() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("codex-home");
    std::fs::create_dir(&home).unwrap();
    let options = FakeLocalOptions {
        account_email: None,
        ..FakeLocalOptions::default()
    };
    let (adapter, pid_file) = local_adapter(directory.path(), &home, &options, false);

    let candidate = local_candidate(&adapter).await;
    let error = match adapter.attach(&candidate).await {
        Ok(_) => panic!("an unauthenticated profile must not attach"),
        Err(error) => error,
    };
    let detail = format!("{error}");
    assert!(
        detail.contains("codex login"),
        "the attach error must tell the owner to sign in: {detail}"
    );

    // The rejected launch must not leave an orphaned child behind.
    let pid = recorded_pid(&pid_file).await;
    wait_until_reaped(pid).await;
}

#[tokio::test]
async fn local_attach_rejects_a_child_serving_another_codex_home() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("codex-home");
    let other = directory.path().join("other-home");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&other).unwrap();
    let options = FakeLocalOptions {
        reported_home: Some(other.clone()),
        ..FakeLocalOptions::default()
    };
    let (adapter, _pid_file) = local_adapter(directory.path(), &home, &options, false);

    let candidate = local_candidate(&adapter).await;
    let error = match adapter.attach(&candidate).await {
        Ok(_) => panic!("a child serving a different home must not attach"),
        Err(error) => error,
    };
    let detail = format!("{error}");
    assert!(
        detail.contains("Codex reports home"),
        "the mismatch must name the reported home: {detail}"
    );
}

#[tokio::test]
async fn local_attach_enforces_the_minimum_release_and_tolerates_newer_ones() {
    let directory = tempfile::tempdir().unwrap();

    // The install probe reports an unsupported release: discovery keeps the
    // profile but marks it Unsupported and refuses the lazy start.
    let old_home = directory.path().join("old-home");
    std::fs::create_dir(&old_home).unwrap();
    let old = FakeLocalOptions {
        probe_version: "0.129.0".into(),
        server_version: "0.129.0".into(),
        ..FakeLocalOptions::default()
    };
    let (adapter, _pid_file) = local_adapter(directory.path(), &old_home, &old, false);
    let old_candidate = local_candidate(&adapter).await;
    assert_eq!(old_candidate.install, InstallState::Unsupported);
    assert!(!adapter.can_start(&old_candidate));
    let error = match adapter.attach(&old_candidate).await {
        Ok(_) => panic!("an unsupported release must not attach"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("older than the minimum supported"),
        "{error}"
    );

    // The probe passes but the running server reports an old release: the
    // initialize gate must reject it too.
    let reported_old_home = directory.path().join("reported-old-home");
    std::fs::create_dir(&reported_old_home).unwrap();
    let reported_old = FakeLocalOptions {
        server_version: "0.129.0".into(),
        ..FakeLocalOptions::default()
    };
    let (adapter, _pid_file) =
        local_adapter(directory.path(), &reported_old_home, &reported_old, false);
    let reported_old_candidate = local_candidate(&adapter).await;
    assert_eq!(reported_old_candidate.install, InstallState::Installed);
    let error = match adapter.attach(&reported_old_candidate).await {
        Ok(_) => panic!("an old running server must not attach"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("older than the minimum supported"),
        "{error}"
    );

    // A newer release is accepted.
    let new_home = directory.path().join("new-home");
    std::fs::create_dir(&new_home).unwrap();
    let newer = FakeLocalOptions {
        probe_version: "0.171.0-alpha.13.2".into(),
        server_version: "0.171.0-alpha.13.2".into(),
        ..FakeLocalOptions::default()
    };
    let (adapter, _pid_file) = local_adapter(directory.path(), &new_home, &newer, false);
    let attached = adapter
        .attach(&local_candidate(&adapter).await)
        .await
        .expect("a newer release attaches");
    drop(attached);
}

#[tokio::test]
async fn allow_unverified_version_relaxes_the_local_gate() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("codex-home");
    std::fs::create_dir(&home).unwrap();
    let options = FakeLocalOptions {
        probe_version: "0.129.0".into(),
        server_version: "0.129.0".into(),
        ..FakeLocalOptions::default()
    };
    let (adapter, _pid_file) = local_adapter(directory.path(), &home, &options, true);

    let candidate = local_candidate(&adapter).await;
    assert_eq!(candidate.install, InstallState::Installed);
    assert!(adapter.can_start(&candidate));
    let attached = adapter
        .attach(&candidate)
        .await
        .expect("the relaxed gate accepts the release");
    drop(attached);
}

#[tokio::test]
async fn local_discovery_reports_install_states_and_a_stable_agent_key() {
    let directory = tempfile::tempdir().unwrap();
    let missing_home = directory.path().join("missing-home");

    // Missing binary: the profile stays visible (so the owner can install) but
    // is never startable.
    let missing = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(directory.path().join("missing-codex")),
        codex_home: Some(missing_home.clone()),
        ..CodexAdapterConfig::default()
    });
    let candidate = local_candidate(&missing).await;
    assert_eq!(candidate.install, InstallState::NotInstalled);
    assert!(!candidate.live);
    assert!(!missing.can_start(&candidate));
    assert_eq!(candidate.profile, "local");
    let key_before_login = candidate.agent_key.clone();
    assert!(!key_before_login.is_empty());

    // The same profile identity survives the first `codex login` creating the
    // home directory: both the agent key and the registration key normalize a
    // not-yet-existing home the same way they normalize an existing one.
    std::fs::create_dir(&missing_home).unwrap();
    let after_login = local_candidate(&missing).await;
    assert_eq!(after_login.agent_key, key_before_login);
    assert_eq!(
        after_login.registration_key, candidate.registration_key,
        "the local registration must stay stable across the first login"
    );

    // An installed but too-old binary is Unsupported and not startable.
    let old_dir = directory.path().join("old");
    std::fs::create_dir(&old_dir).unwrap();
    let old = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(fake_version_binary(&old_dir, "0.129.0")),
        codex_home: Some(directory.path().join("old-home")),
        ..CodexAdapterConfig::default()
    });
    let old_candidate = local_candidate(&old).await;
    assert_eq!(old_candidate.install, InstallState::Unsupported);
    assert!(!old.can_start(&old_candidate));

    // A compatible release is Installed, not live, and startable.
    let good_dir = directory.path().join("good");
    std::fs::create_dir(&good_dir).unwrap();
    let good = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(fake_version_binary(&good_dir, "0.130.0")),
        codex_home: Some(directory.path().join("good-home")),
        ..CodexAdapterConfig::default()
    });
    let good_candidate = local_candidate(&good).await;
    assert_eq!(good_candidate.install, InstallState::Installed);
    assert!(!good_candidate.live);
    assert!(good.can_start(&good_candidate));
    assert_eq!(good_candidate.profile, "local");
    assert_eq!(good_candidate.endpoint.descriptor, "local-stdio");
    assert!(good_candidate.label.ends_with(" · Local"));
}

#[tokio::test]
async fn an_external_endpoint_candidate_is_never_lazily_started() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(std::sync::Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);

    let external = adapter
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| {
            candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
        })
        .expect("configured external candidate");
    assert!(!adapter.can_start(&external));
    let _ = (store, server);
}
