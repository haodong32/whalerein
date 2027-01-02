//! Session selector resolution through the real CLI dispatch path.
//!
//! These cases cover the contracts the pure `session_target` unit tests cannot:
//! `WHALEREIN_SESSION`, the local-inventory fast path, and the single bounded
//! page a short prefix is expanded against.

use super::coverage_tests::Fixture;
use super::session_target::SESSION_ENV;
use super::*;
use whalerein_core::api::test_support::wire as whalerein_proto;

fn session_row(id: &str, title: &str) -> whalerein_proto::SessionSummary {
    whalerein_proto::SessionSummary {
        session_id: id.into(),
        title: title.into(),
        cwd: "/work".into(),
        updated_at_unix_ms: 1,
        agent_available: true,
        instance_id: "test-agent".into(),
        ..Default::default()
    }
}

fn seed(f: &Fixture, sessions: Vec<whalerein_proto::SessionSummary>) {
    f.access.host.lock().unwrap().sessions = sessions;
}

fn reset_list_calls(f: &Fixture) {
    let mut host = f.access.host.lock().unwrap();
    host.list_sessions_calls = 0;
    host.list_sessions_cursors.clear();
}

fn list_calls(f: &Fixture) -> usize {
    f.access.host.lock().unwrap().list_sessions_calls
}

fn target_session(outcome: &CliOutcome) -> String {
    outcome.to_json()["data"]["target"]["session_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn error_message(outcome: &CliOutcome) -> String {
    outcome.to_json()["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Run one command that reads `WHALEREIN_SESSION`, restoring the variable after
/// the test so no later case observes it.
struct EnvironmentRestore(Option<std::ffi::OsString>);

impl EnvironmentRestore {
    fn new() -> Self {
        let previous = std::env::var_os(SESSION_ENV);
        std::env::remove_var(SESSION_ENV);
        Self(previous)
    }

    fn set(&self, value: &str) {
        std::env::set_var(SESSION_ENV, value);
    }

    fn clear(&self) {
        std::env::remove_var(SESSION_ENV);
    }
}

impl Drop for EnvironmentRestore {
    fn drop(&mut self) {
        match self.0.take() {
            Some(previous) => std::env::set_var(SESSION_ENV, previous),
            None => std::env::remove_var(SESSION_ENV),
        }
    }
}

#[tokio::test]
async fn env_whalerein_session_isolates_target_and_cli_arg_overrides_env() {
    let f = Fixture::paired().await;
    let environment = EnvironmentRestore::new();

    // Missing and blank values are local argument errors that name the variable.
    for absent in [None, Some("   ")] {
        if let Some(value) = absent {
            environment.set(value);
        } else {
            environment.clear();
        }
        let missing = f.run(&["session", "show", "-"]).await;
        assert_eq!(missing.exit, 2, "{missing:?}");
        assert_eq!(missing.to_json()["error"]["code"], "invalid_argument");
        assert!(
            error_message(&missing).contains("WHALEREIN_SESSION"),
            "{missing:?}"
        );
    }
    assert_eq!(
        list_calls(&f),
        0,
        "a missing environment value must not reach the Host"
    );

    // The environment supplies the target for the explicit `-` placeholder;
    // the unknown value costs exactly one bounded recent page.
    environment.set("env-session");
    let from_environment = f.run(&["session", "show", "-"]).await;
    assert_eq!(from_environment.exit, 0, "{from_environment:?}");
    assert_eq!(target_session(&from_environment), "env-session");
    assert_eq!(list_calls(&f), 1);
    assert_eq!(f.access.host.lock().unwrap().last_list_sessions_limit, 100);

    // An explicit id wins over the environment for the same invocation.
    let explicit = f.run(&["session", "show", "cli-session"]).await;
    assert_eq!(explicit.exit, 0, "{explicit:?}");
    assert_eq!(target_session(&explicit), "cli-session");
    assert_eq!(list_calls(&f), 2);
}

#[tokio::test]
async fn prefix_exact_full_id_skips_list_query() {
    let f = Fixture::paired().await;
    // `session-1` is also a strict prefix of `session-10`; the exact local
    // match must win and run with no inventory request at all.
    seed(
        &f,
        vec![
            session_row("session-1", "One"),
            session_row("session-10", "Ten"),
        ],
    );
    let listed = f.run(&["session", "list"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    reset_list_calls(&f);

    let exact = f.run(&["session", "show", "session-1"]).await;
    assert_eq!(exact.exit, 0, "{exact:?}");
    assert_eq!(target_session(&exact), "session-1");
    assert_eq!(list_calls(&f), 0);
}

#[tokio::test]
async fn prefix_cold_inventory_expands_a_unique_recent_match() {
    let f = Fixture::paired().await;
    // Nothing is cached for this profile yet; the page alone proves the target.
    seed(
        &f,
        vec![
            session_row("session-alpha", "Alpha plan"),
            session_row("session-beta", "Beta plan"),
        ],
    );
    reset_list_calls(&f);

    let expanded = f.run(&["session", "show", "SESSION-ALP"]).await;
    assert_eq!(expanded.exit, 0, "{expanded:?}");
    assert_eq!(target_session(&expanded), "session-alpha");

    let host = f.access.host.lock().unwrap();
    assert_eq!(host.list_sessions_calls, 1);
    assert_eq!(host.list_sessions_cursors, [None]);
    assert_eq!(host.last_list_sessions_limit, 100);
}

#[tokio::test]
async fn prefix_page_miss_forwards_the_literal_full_id() {
    let f = Fixture::paired().await;
    // The recent page knows nothing about this older full id; the literal
    // argument must still reach the Host instead of a false prefix failure.
    reset_list_calls(&f);

    let resolved = f.run(&["session", "show", "session-old-full-id"]).await;
    assert_eq!(resolved.exit, 0, "{resolved:?}");
    assert_eq!(target_session(&resolved), "session-old-full-id");
    assert_eq!(list_calls(&f), 1);
}

#[tokio::test]
async fn prefix_unique_match_expands_to_full_id() {
    let f = Fixture::paired().await;
    seed(
        &f,
        vec![
            session_row("session-alpha", "Alpha plan"),
            session_row("session-beta", "Beta plan"),
        ],
    );
    let listed = f.run(&["session", "list"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    reset_list_calls(&f);

    // Case-insensitive prefix comparison resolves to the one full id.
    let expanded = f.run(&["session", "show", "SESSION-ALP"]).await;
    assert_eq!(expanded.exit, 0, "{expanded:?}");
    assert_eq!(target_session(&expanded), "session-alpha");

    // Exactly one bounded first page, never a paginated traversal.
    let host = f.access.host.lock().unwrap();
    assert_eq!(host.list_sessions_calls, 1);
    assert_eq!(host.list_sessions_cursors, [None]);
    assert_eq!(host.last_list_sessions_limit, 100);
}

#[tokio::test]
async fn prefix_ambiguous_returns_exit_2_with_sanitized_candidates() {
    let f = Fixture::paired().await;
    seed(
        &f,
        vec![
            session_row("session-alpha", "Alpha\u{1b}[31mRed\nline"),
            session_row("session-alpine", "Alpine"),
            session_row("session-alps", "Alps"),
            session_row("session-altitude", "Altitude"),
            session_row("session-alter", "Alter"),
            session_row("session-almanac", "Almanac"),
            session_row("session-beta", "Beta"),
        ],
    );
    let listed = f.run(&["session", "list"]).await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    reset_list_calls(&f);

    let ambiguous = f.run(&["session", "show", "session-al"]).await;
    assert_eq!(ambiguous.exit, 2, "{ambiguous:?}");
    assert_eq!(
        ambiguous.to_json()["error"]["code"],
        "invalid_argument",
        "{ambiguous:?}"
    );
    let message = error_message(&ambiguous);
    assert!(message.contains("matches 6 recent sessions"), "{message}");
    assert_eq!(
        message.matches('(').count(),
        5,
        "at most five candidates: {message}"
    );
    for forbidden in ['\u{1b}', '\n', '\r', '\t'] {
        assert!(!message.contains(forbidden), "{message:?}");
    }
    assert!(message.contains("Alpha"), "{message}");
    assert!(message.contains("pass the full session ID"), "{message}");
    assert_eq!(list_calls(&f), 1);
    assert_eq!(f.access.host.lock().unwrap().last_list_sessions_limit, 100);
}

#[tokio::test]
async fn prefix_no_match_returns_not_found_exit_3() {
    let f = Fixture::paired().await;
    seed(&f, vec![session_row("session-beta", "Beta plan")]);
    {
        let mut host = f.access.host.lock().unwrap();
        host.fail_get_session_for = Some((
            "session-alph".to_owned(),
            whalerein_proto::ErrorCode::NotFound,
        ));
        host.list_sessions_calls = 0;
    }

    // No recent session matches the prefix, so the literal argument is
    // forwarded; the Host's not_found keeps the documented exit band.
    let missing = f.run(&["session", "show", "session-alph"]).await;
    assert_eq!(missing.exit, 3, "{missing:?}");
    assert_eq!(missing.to_json()["error"]["code"], "not_found");
    assert!(!error_message(&missing).is_empty());
    assert_eq!(list_calls(&f), 1);
}

#[tokio::test]
async fn cold_cache_full_uuid_skips_list_sessions_page() {
    let f = Fixture::paired().await;
    let uuid = "0195a2c4-7f3b-7000-8000-123456789abc";
    seed(&f, vec![session_row(uuid, "UUID session")]);
    reset_list_calls(&f);

    // Cold local cache + canonical full UUID: zero extra list_sessions RTTs.
    let direct = f.run(&["session", "show", uuid]).await;
    assert_eq!(direct.exit, 0, "{direct:?}");
    assert_eq!(target_session(&direct), uuid);
    assert_eq!(
        list_calls(&f),
        0,
        "a canonical full UUID must not trigger an extra recent-page read"
    );

    // A short prefix of the same UUID still expands against one recent page.
    let expanded = f.run(&["session", "show", "0195a2c4"]).await;
    assert_eq!(expanded.exit, 0, "{expanded:?}");
    assert_eq!(target_session(&expanded), uuid);
    assert_eq!(list_calls(&f), 1);
}

#[tokio::test]
async fn app_open_session_positional_honors_the_environment_and_prefix() {
    let f = Fixture::paired().await;
    seed(&f, vec![session_row("session-alpha", "Alpha plan")]);
    let environment = EnvironmentRestore::new();

    // `app open <SESSION_ID>` is the headless mobile client's one
    // `<SESSION_ID>` positional, so the same selector policy applies: `-`
    // reads WHALEREIN_SESSION and a unique prefix expands against the recent
    // page instead of opening a conversation named after the literal input.
    environment.set("session-alpha");
    let from_environment = f.run(&["app", "open", "-"]).await;
    assert_eq!(from_environment.exit, 0, "{from_environment:?}");
    assert_eq!(
        from_environment.to_json()["data"]["snapshot"]["state"]["session"]["session_id"],
        "session-alpha",
        "{from_environment:?}"
    );

    environment.clear();
    // A fresh client for the prefix case keeps the second read independent of
    // the first journey's open conversation and watch state.
    let f = Fixture::paired().await;
    seed(&f, vec![session_row("session-alpha", "Alpha plan")]);
    reset_list_calls(&f);
    let from_prefix = f.run(&["app", "open", "SESSION-ALP"]).await;
    assert_eq!(from_prefix.exit, 0, "{from_prefix:?}");
    assert_eq!(
        from_prefix.to_json()["data"]["snapshot"]["state"]["session"]["session_id"],
        "session-alpha",
        "{from_prefix:?}"
    );
    assert_eq!(
        list_calls(&f),
        1,
        "a cold inventory expands one unique prefix with exactly one page read"
    );
}

#[tokio::test]
async fn app_open_with_host_preserves_resolved_host_id() {
    let f = Fixture::paired().await;
    // Make host-2 the default host so an unpreserved host_id would fall back
    // to host-2 via resolve_operation_host(None) instead of opening host-1.
    f.enable_second_host("session-default", "host-2").await;
    seed(&f, vec![session_row("session-beta", "Beta on host-1")]);

    let opened = f
        .run(&["app", "open", "SESSION-BET", "--host", "host-1"])
        .await;
    assert_eq!(opened.exit, 0, "{opened:?}");
    let session = &opened.to_json()["data"]["snapshot"]["state"]["session"];
    assert_eq!(session["host_id"], "host-1", "{opened:?}");
    assert_eq!(session["session_id"], "session-beta", "{opened:?}");
}

fn session_row_at(
    id: &str,
    cwd: &str,
    updated_at_unix_ms: i64,
    archived: bool,
) -> whalerein_proto::SessionSummary {
    whalerein_proto::SessionSummary {
        cwd: cwd.into(),
        updated_at_unix_ms,
        archived,
        ..session_row(id, id)
    }
}

#[tokio::test]
async fn latest_placeholder_resolves_the_newest_visible_session() {
    let f = Fixture::paired().await;
    seed(
        &f,
        vec![
            session_row_at("session-archived-newest", "/work", 300, true),
            session_row_at("session-newest", "/work", 200, false),
            session_row_at("session-older", "/work", 100, false),
        ],
    );
    reset_list_calls(&f);

    let latest = f.run(&["session", "show", "@latest"]).await;
    assert_eq!(latest.exit, 0, "{latest:?}");
    assert_eq!(target_session(&latest), "session-newest");
    assert_eq!(list_calls(&f), 1, "`@latest` reads exactly one recent page");
}

#[tokio::test]
async fn latest_placeholder_falls_back_to_archived_rows() {
    let f = Fixture::paired().await;
    seed(
        &f,
        vec![
            session_row_at("archived-new", "/work", 200, true),
            session_row_at("archived-old", "/work", 100, true),
        ],
    );
    reset_list_calls(&f);

    let latest = f.run(&["session", "show", "@latest"]).await;
    assert_eq!(latest.exit, 0, "{latest:?}");
    assert_eq!(target_session(&latest), "archived-new");
}

#[tokio::test]
async fn latest_placeholder_on_an_empty_page_is_a_local_not_found() {
    let f = Fixture::paired().await;
    seed(&f, Vec::new());
    reset_list_calls(&f);

    let missing = f.run(&["session", "show", "@latest"]).await;
    assert_eq!(missing.exit, 3, "{missing:?}");
    let value = missing.to_json();
    assert_eq!(value["error"]["code"], "not_found");
    let message = error_message(&missing);
    assert!(message.contains("@latest"), "{message}");
    assert!(message.contains("no recent session"), "{message}");
    // The fake Host answers a metadata read for any id it is asked about, so a
    // forwarded literal would exit 0. Exit 3 proves `@latest` never left the
    // CLI, and exactly one recent page was read to make the decision.
    assert_eq!(list_calls(&f), 1);
}

#[tokio::test]
async fn latest_placeholder_on_an_unreadable_page_is_a_local_not_found() {
    let f = Fixture::paired().await;
    seed(&f, vec![session_row("session-1", "One")]);
    f.access.host.lock().unwrap().wrong_payload = true;

    let missing = f.run(&["session", "show", "@latest"]).await;
    assert_eq!(missing.exit, 3, "{missing:?}");
    assert_eq!(missing.to_json()["error"]["code"], "not_found");
}

#[tokio::test]
async fn session_list_cwd_filters_before_the_display_limit() {
    let f = Fixture::paired().await;
    seed(
        &f,
        vec![
            session_row_at("session-other", "/other", 300, false),
            session_row_at("session-cwd-new", "/work/project", 200, false),
            session_row_at("session-cwd-old", "/work/project/", 100, false),
        ],
    );

    // The trailing slash normalizes to the same directory and the filter runs
    // before `--limit`, so a truncate-first implementation would return the
    // unrelated newest row instead.
    let listed = f
        .run(&["session", "list", "--cwd", "/work/project/", "--limit", "1"])
        .await;
    assert_eq!(listed.exit, 0, "{listed:?}");
    let value = listed.to_json();
    assert_eq!(value["data"]["total"], 2);
    assert_eq!(value["data"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        value["data"]["sessions"][0]["session_id"],
        "session-cwd-new"
    );
}

#[tokio::test]
async fn bug49_app_select_model_session_resolves_selectors_and_cancels_pre_dispatch() {
    let f = Fixture::paired().await;
    seed(&f, vec![session_row("session-alpha", "Alpha plan")]);
    {
        let mut host = f.access.host.lock().unwrap();
        host.model_selection_available = true;
    }

    // `@latest` must resolve to `session-alpha` via one recent page read before
    // `LoadSessionModelCatalog` runs, instead of forwarding the literal `@latest`.
    reset_list_calls(&f);
    let selected = f
        .run(&[
            "app",
            "select-model",
            "provider",
            "model",
            "--session",
            "@latest",
        ])
        .await;
    assert_eq!(
        list_calls(&f),
        1,
        "`app select-model --session @latest` must resolve `@latest` via one recent page read: {selected:?}"
    );
    assert_ne!(
        selected.to_json()["error"]["code"],
        "not_found",
        "`@latest` must resolve to `session-alpha`: {selected:?}"
    );

    // Unique prefix must also expand via one recent page read.
    reset_list_calls(&f);
    let from_prefix = f
        .run(&[
            "app",
            "select-model",
            "provider",
            "model",
            "--session",
            "SESSION-ALP",
        ])
        .await;
    assert_eq!(
        list_calls(&f),
        1,
        "`app select-model --session <prefix>` must expand against one recent page: {from_prefix:?}"
    );
    assert_ne!(
        from_prefix.to_json()["error"]["code"],
        "not_found",
        "prefix must resolve to `session-alpha`: {from_prefix:?}"
    );

    // `-` must read `WHALEREIN_SESSION` (missing env is a local invalid_argument, exit 2).
    let environment = EnvironmentRestore::new();
    let missing_env = f
        .run(&["app", "select-model", "provider", "model", "--session", "-"])
        .await;
    assert_eq!(missing_env.exit, 2, "{missing_env:?}");
    assert_eq!(
        missing_env.to_json()["error"]["code"],
        "invalid_argument",
        "{missing_env:?}"
    );
    drop(environment);

    // Pre-dispatch Ctrl-C during session resolution must report exit 2
    // (`cancelled`), not exit 7 (`unknown`), because nothing was submitted.
    let commands_before = f.access.host.lock().unwrap().commands_seen;
    let interrupted = f
        .run_with_interrupt(
            &[
                "app",
                "select-model",
                "provider",
                "model",
                "--session",
                "@latest",
            ],
            std::future::ready(()),
        )
        .await;
    assert_eq!(interrupted.exit, 2, "{interrupted:?}");
    assert_eq!(
        interrupted.to_json()["error"]["code"],
        "cancelled",
        "{interrupted:?}"
    );
    assert_eq!(
        f.access.host.lock().unwrap().commands_seen,
        commands_before,
        "pre-dispatch cancellation must not submit any Host command"
    );
}
